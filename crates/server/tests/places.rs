//! The map: photos placed by their EXIF GPS tags, grouped by area, and the photos of one group.

mod support;

use axum::http::StatusCode;
use cleanroom_api::{Album, MediaPage, Place};
use cleanroom_testkit::*;
use serde_json::json;
use support::*;

const LISBON_1: &str = "dedup/2024/05/lisbon-1.jpg";
const LISBON_2: &str = "dedup/2024/05/lisbon-2.jpg";
const PARIS: &str = "dedup/2025/01/paris.jpg";

async fn get<T: serde::de::DeserializeOwned>(router: &axum::Router, uri: &str, token: &str) -> T {
    let (status, _, body) = send(router, "GET", uri, Some(token), None).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn photos_are_placed_by_their_gps_tags_and_grouped_by_area() {
    let env = Env::new();
    for (seed, name, date, gps) in [
        (21, "lisbon-1.jpg", "2024:05:01 10:00:00", Some((38.7223, -9.1393))),
        (22, "lisbon-2.jpg", "2024:05:03 10:00:00", Some((38.7100, -9.1400))),
        (23, "paris.jpg", "2025:01:02 10:00:00", Some((48.8566, 2.3522))),
        (24, "nowhere.jpg", "2025:02:02 10:00:00", None),
    ] {
        let mut tags = exif(date);
        if let Some((lat, lon)) = gps {
            tags = tags.gps(lat, lon);
        }
        save_jpeg(&scene(seed), &env.source.join(name), 90, Some(&tags));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 4);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;

    assert_eq!(send(&router, "GET", "/api/v1/places", None, None).await.0, StatusCode::UNAUTHORIZED);

    // World view: two groups, Lisbon (2 photos) and Paris; the photo without coordinates is not on the map.
    let world: Vec<Place> = get(&router, "/api/v1/places?zoom=2", &token).await;
    assert_eq!(world.iter().map(|p| p.count).collect::<Vec<_>>(), [2, 1]);
    let lisbon = &world[0];
    assert_eq!(lisbon.cover, LISBON_2, "the newest photo");
    assert!((lisbon.lat - 38.716).abs() < 0.01 && (lisbon.lon + 9.14).abs() < 0.01, "{lisbon:?}");

    // The photos of a group are exactly the ones it counts.
    let area = |p: &Place| format!("/api/v1/places/photos?south={}&west={}&north={}&east={}", p.south, p.west, p.north, p.east);
    let page: MediaPage = get(&router, &area(lisbon), &token).await;
    assert_eq!(page.items.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), [LISBON_2, LISBON_1]);
    let page: MediaPage = get(&router, &area(&world[1]), &token).await;
    assert_eq!(page.items.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), [PARIS]);

    // Street level: three groups.
    let street: Vec<Place> = get(&router, "/api/v1/places?zoom=16", &token).await;
    assert_eq!(street.len(), 3);
    for place in &street {
        let page: MediaPage = get(&router, &area(place), &token).await;
        assert_eq!(page.total, 1, "{place:?}");
    }
    let bad = "/api/v1/places/photos?south=10&west=0&north=5&east=1";
    assert_eq!(send(&router, "GET", bad, Some(&token), None).await.0, StatusCode::BAD_REQUEST);

    // A locked album keeps its photos off the map.
    let (_, _, body) = send(&router, "POST", "/api/v1/albums", Some(&token), Some(json!({"name": "Paris"}))).await;
    let album: Album = serde_json::from_slice(&body).unwrap();
    send(&router, "POST", &format!("/api/v1/albums/{}/items", album.id), Some(&token), Some(json!({"paths": [PARIS]}))).await;
    send(&router, "POST", &format!("/api/v1/albums/{}/password", album.id), Some(&token),
         Some(json!({"password": "open sesame"}))).await;
    send(&router, "POST", &format!("/api/v1/albums/{}/lock", album.id), Some(&token), None).await;
    let world: Vec<Place> = get(&router, "/api/v1/places?zoom=2", &token).await;
    assert_eq!(world.iter().map(|p| p.count).collect::<Vec<_>>(), [2]);
    let paris = Place { south: 45.0, west: 0.0, north: 67.5, east: 22.5, ..world[0].clone() };
    let page: MediaPage = get(&router, &area(&paris), &token).await;
    assert_eq!(page.total, 0);
}
