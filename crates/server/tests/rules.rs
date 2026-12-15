//! Content labels and rules over HTTP, with small deterministic models: a sensitive picture "detector" for which red
//! is sensitive, and a search model made of mean colours and the words red, green and blue.

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use cleanroom_ai::{normalise, Embed, RateSensitive};
use cleanroom_api::{Album, Job, JobState, LabelCount, SensitiveStatus};
use cleanroom_testkit::*;
use image::{Rgb, RgbImage};
use serde_json::json;
use support::*;

struct RedIsSensitive;

impl RateSensitive for RedIsSensitive {
    fn model(&self) -> &str {
        "test-red"
    }

    fn scores(&mut self, pictures: &[RgbImage]) -> anyhow::Result<Vec<f32>> {
        Ok(pictures
            .iter()
            .map(|p| {
                let (r, g, b) = p.pixels().fold((0f32, 0f32, 0f32), |(r, g, b), x| (r + x[0] as f32, g + x[1] as f32, b + x[2] as f32));
                r / (r + g + b).max(1.0)
            })
            .collect())
    }
}

struct Colours;

impl Embed for Colours {
    fn model(&self) -> &str {
        "test-colours"
    }

    fn images(&mut self, images: &[RgbImage]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(images
            .iter()
            .map(|p| {
                let (r, g, b) = p.pixels().fold((0f32, 0f32, 0f32), |(r, g, b), x| (r + x[0] as f32, g + x[1] as f32, b + x[2] as f32));
                normalise(vec![r, g, b])
            })
            .collect())
    }

    fn text(&mut self, text: &str) -> anyhow::Result<Vec<f32>> {
        let has = |word: &str| if text.contains(word) { 1.0 } else { 0.0 };
        Ok(normalise(vec![has("red"), has("green"), has("blue")]))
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

async fn run_job(router: &axum::Router, state: &cleanroom_server::AppState, token: &str, body: serde_json::Value) -> Job {
    let (code, _, bytes) = send(router, "POST", "/api/v1/jobs", Some(token), Some(body)).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let job = finished(state, serde_json::from_slice::<Job>(&bytes).unwrap().id).await;
    assert_eq!(job.state, JobState::Done, "{:?}", job.error);
    job
}

async fn album_count(router: &axum::Router, token: &str, id: i64) -> i64 {
    let (_, _, body) = send(router, "GET", &format!("/api/v1/albums/{id}"), Some(token), None).await;
    serde_json::from_slice::<Album>(&body).unwrap().count
}

async fn labels(router: &axum::Router, token: &str) -> Vec<LabelCount> {
    let (_, _, body) = send(router, "GET", "/api/v1/labels", Some(token), None).await;
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn labels_blur_their_photos_and_send_them_to_albums() {
    let env = Env::new();
    for (name, rgb, seed) in [("red1", [210, 10, 10], 1), ("red2", [200, 15, 12], 2), ("crimson", [205, 12, 18], 3),
                              ("blue1", [10, 10, 200], 4), ("blue2", [15, 12, 205], 5), ("cyan", [10, 190, 200], 6),
                              ("grey", [120, 120, 120], 7), ("green", [10, 210, 10], 8)] {
        save_jpeg(&colour(rgb, seed), &env.source.join(format!("{name}.jpg")), 90, Some(&exif("2024:06:01 10:00:00")));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 8);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = token.as_str();
    state.ai.sensitive.set(Box::new(RedIsSensitive));
    state.ai.set_embedder(Box::new(Colours));

    // The detector: red pictures are sensitive, and the Sensitive label blurs them.
    let report = run_job(&router, &state, t, json!({"kind": "sensitive"})).await;
    let report: serde_json::Value = serde_json::from_str(report.report.as_deref().unwrap()).unwrap();
    assert_eq!((report["rated"].as_u64(), report["sensitive"].as_u64()), (Some(8), Some(3)));
    let (_, _, body) = send(&router, "GET", "/api/v1/sensitive/status", Some(t), None).await;
    let status: SensitiveStatus = serde_json::from_slice(&body).unwrap();
    assert_eq!((status.scanned, status.images, status.sensitive), (8, 8, 3));
    let (_, _, body) = send(&router, "GET", "/api/v1/sensitive", Some(t), None).await;
    let blurred: Vec<String> = serde_json::from_slice(&body).unwrap();
    assert_eq!(blurred.len(), 3);
    assert!(blurred.iter().all(|p| p.contains("red") || p.contains("crimson")));

    // A blurred thumbnail keeps its size but not its detail.
    let red = blurred.iter().find(|p| p.contains("red1")).unwrap().clone();
    let (_, kind, plain) = send(&router, "GET", &format!("/api/v1/thumbnail?path={red}"), Some(t), None).await;
    let (_, _, soft) = send(&router, "GET", &format!("/api/v1/thumbnail?path={red}&blur=1"), Some(t), None).await;
    assert_eq!(kind, "image/jpeg");
    let (plain, soft) = (image::load_from_memory(&plain).unwrap(), image::load_from_memory(&soft).unwrap());
    assert_eq!((plain.width(), plain.height()), (soft.width(), soft.height()));
    assert_ne!(plain.to_rgb8().as_raw(), soft.to_rgb8().as_raw());

    // A rule: sensitive pictures go straight to an album.
    let (_, _, body) = send(&router, "POST", "/api/v1/albums", Some(t), Some(json!({"name": "Private"}))).await;
    let private = serde_json::from_slice::<Album>(&body).unwrap().id;
    let sensitive = labels(&router, t).await.into_iter().find(|l| l.kind == "sensitive").unwrap();
    let (code, _, _) = send(&router, "PATCH", &format!("/api/v1/labels/{}", sensitive.id), Some(t),
                            Some(json!({"album_id": private}))).await;
    assert_eq!(code, StatusCode::OK);
    for _ in 0..100 {
        if album_count(&router, t, private).await == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(album_count(&router, t, private).await, 3, "the rule sent the photos it already knew");

    // Taken out by hand, a photo stays out; a new sensitive photo still goes in.
    send(&router, "POST", &format!("/api/v1/albums/{private}/items/remove"), Some(t), Some(json!({"paths": [red]}))).await;
    save_jpeg(&colour([205, 12, 8], 9), &env.source.join("red3.jpg"), 90, Some(&exif("2024:06:02 10:00:00")));
    run_job(&router, &state, t, json!({"kind": "import", "source": env.source.display().to_string()})).await;
    for _ in 0..200 {
        let (_, _, body) = send(&router, "GET", &format!("/api/v1/albums/{private}/items"), Some(t), None).await;
        let items: cleanroom_api::MediaPage = serde_json::from_slice(&body).unwrap();
        if items.items.iter().any(|m| m.path.contains("red3")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (_, _, body) = send(&router, "GET", &format!("/api/v1/albums/{private}/items"), Some(t), None).await;
    let items: cleanroom_api::MediaPage = serde_json::from_slice(&body).unwrap();
    let paths: Vec<&str> = items.items.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(paths.iter().any(|p| p.contains("red3")), "the new photo was rated and sent: {paths:?}");
    assert!(!paths.contains(&red.as_str()), "the photo taken out stays out");

    // A label of one's own, described in words, blurring and sending its photos too.
    let (_, _, body) = send(&router, "POST", "/api/v1/albums", Some(t), Some(json!({"name": "Greenery"}))).await;
    let greenery = serde_json::from_slice::<Album>(&body).unwrap().id;
    run_job(&router, &state, t, json!({"kind": "index"})).await;
    let (code, _, body) = send(&router, "POST", "/api/v1/labels", Some(t),
                               Some(json!({"name": "Green things", "prompts": ["something green"], "blur": true,
                                           "album_id": greenery}))).await;
    assert_eq!(code, StatusCode::CREATED);
    let mine: LabelCount = serde_json::from_slice(&body).unwrap();
    assert_eq!((mine.count, mine.blur, mine.album_id), (1, true, Some(greenery)));
    for _ in 0..100 {
        if album_count(&router, t, greenery).await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(album_count(&router, t, greenery).await, 1);
    let (_, _, body) = send(&router, "GET", "/api/v1/sensitive", Some(t), None).await;
    let blurred: Vec<String> = serde_json::from_slice(&body).unwrap();
    assert!(blurred.iter().any(|p| p.contains("green")), "a label of one's own can blur too");

    // What is refused.
    let refused = |body: serde_json::Value| {
        let router = router.clone();
        let token = token.clone();
        async move { send(&router, "POST", "/api/v1/labels", Some(&token), Some(body)).await.0 }
    };
    assert_eq!(refused(json!({"name": "Nothing", "prompts": []})).await, StatusCode::BAD_REQUEST);
    assert_eq!(refused(json!({"name": " ", "prompts": ["a cat"]})).await, StatusCode::BAD_REQUEST);
    let (_, _, body) = send(&router, "POST", "/api/v1/albums", Some(t),
                            Some(json!({"name": "Smart", "rules": {"period": "2024"}}))).await;
    let smart = serde_json::from_slice::<Album>(&body).unwrap().id;
    assert_eq!(refused(json!({"name": "To smart", "prompts": ["a cat"], "album_id": smart})).await, StatusCode::BAD_REQUEST);
    assert_eq!(send(&router, "PATCH", &format!("/api/v1/labels/{}", sensitive.id), Some(t),
                    Some(json!({"prompts": ["anything"]}))).await.0, StatusCode::BAD_REQUEST, "the detector has no phrases");
    assert_eq!(send(&router, "DELETE", &format!("/api/v1/labels/{}", mine.id), Some(t), None).await.0, StatusCode::NO_CONTENT);
    assert!(labels(&router, t).await.iter().all(|l| l.id != mine.id));
}
