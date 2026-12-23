//! Text in photos: searches with `ocr:` tags, the status, and the reading job without its models.

mod support;

use axum::http::StatusCode;
use cleanroom_testkit::*;
use serde_json::{json, Value};
use support::*;

#[tokio::test]
async fn photos_are_found_by_the_text_they_show() {
    let env = Env::new();
    for (seed, name, date) in [(1, "shop.jpg", "2024:07:14 10:00:00"), (2, "menu.jpg", "2023:01:02 10:00:00"),
                               (3, "beach.jpg", "2025:03:01 10:00:00")] {
        save_jpeg(&scene(seed), &env.source.join(name), 90, Some(&exif(date)));
    }
    run(&env.library, &env.source);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let texts = [("dedup/2024/07/shop.jpg", "Boulangerie du Port\nOuvert le dimanche"),
                 ("dedup/2023/01/menu.jpg", "MENU du jour\nBoulangerie"), ("dedup/2025/03/beach.jpg", "")];
    let texts: Vec<(String, String)> = texts.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
    state.store.put_ocr(cleanroom_server::ocr::MODEL, &texts, "2026-12-23T00:00:00Z").await.unwrap();

    let search = |q: &str| {
        let (router, token) = (router.clone(), token.clone());
        let uri = format!("/api/v1/search?q={}", q.bytes().map(|b| format!("%{b:02X}")).collect::<String>());
        async move {
            let (code, _, body) = send(&router, "GET", &uri, Some(&token), None).await;
            assert_eq!(code, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let results: Value = serde_json::from_slice(&body).unwrap();
            results["hits"].as_array().unwrap().iter().map(|h| h["item"]["path"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    // Every form of the tag; newest first; every term required.
    assert_eq!(search(r#"ocr:"boulangerie""#).await, ["dedup/2024/07/shop.jpg", "dedup/2023/01/menu.jpg"]);
    assert_eq!(search(r#"ocr: "Boulangerie""#).await, ["dedup/2024/07/shop.jpg", "dedup/2023/01/menu.jpg"]);
    assert_eq!(search("ocr:menu").await, ["dedup/2023/01/menu.jpg"]);
    assert_eq!(search(r#"ocr:"du port" ocr:dimanche"#).await, ["dedup/2024/07/shop.jpg"]);
    assert!(search(r#"ocr:"nothing like this""#).await.is_empty());
    // Words besides the tag, without the search model: the text matches still come, by date.
    assert_eq!(search(r#"a shop ocr:"boulangerie""#).await.len(), 2);

    let (code, _, body) = send(&router, "GET", "/api/v1/ocr/status", Some(&token), None).await;
    assert_eq!(code, StatusCode::OK);
    let status: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status["read"].as_i64(), status["images"].as_i64(), status["with_text"].as_i64()), (Some(3), Some(3), Some(2)));
    assert_eq!(status["installed"], false);

    // A reading job: here nothing is left to read.
    let (code, _, body) = send(&router, "POST", "/api/v1/jobs", Some(&token), Some(json!({"kind": "ocr"}))).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{}", String::from_utf8_lossy(&body));
    let job: Value = serde_json::from_slice(&body).unwrap();
    let id = job["id"].as_i64().unwrap();
    // Nothing left to read here: the job ends at once without loading the models.
    let mut state_name = String::new();
    for _ in 0..50 {
        let (_, _, body) = send(&router, "GET", &format!("/api/v1/jobs/{id}"), Some(&token), None).await;
        let job: Value = serde_json::from_slice(&body).unwrap();
        state_name = job["state"].as_str().unwrap_or_default().to_string();
        if state_name == "done" || state_name == "failed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(state_name, "done");
}
