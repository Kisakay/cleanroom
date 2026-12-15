//! Albums (manual and smart), their order and cover, and read-only share links, on a real imported library.

mod support;

use axum::http::StatusCode;
use cleanroom_api::{Album, MediaPage, Share, SharedAlbum};
use cleanroom_testkit::*;
use serde_json::json;
use support::*;

const A: &str = "dedup/2023/05/a.jpg";
const B: &str = "dedup/2024/07/b.jpg";
const C: &str = "dedup/2025/01/c.jpg";

async fn library() -> (Env, axum::Router, String) {
    let env = Env::new();
    for (seed, name, date) in [(11, "a.jpg", "2023:05:01 10:00:00"), (12, "b.jpg", "2024:07:14 10:00:00"),
                               (13, "c.jpg", "2025:01:02 10:00:00")] {
        save_jpeg(&scene(seed), &env.source.join(name), 90, Some(&exif(date)));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 3);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    (env, router, token)
}

async fn json<T: serde::de::DeserializeOwned>(router: &axum::Router, method: &str, uri: &str, token: Option<&str>,
                                              body: Option<serde_json::Value>) -> (StatusCode, Option<T>) {
    let (status, _, bytes) = send(router, method, uri, token, body).await;
    (status, serde_json::from_slice(&bytes).ok())
}

fn paths(page: &MediaPage) -> Vec<&str> {
    page.items.iter().map(|m| m.path.as_str()).collect()
}

#[tokio::test]
async fn manual_albums_order_cover_and_items() {
    let (_env, router, token) = library().await;
    let t = Some(token.as_str());
    let (status, album) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "Holidays"}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = album.unwrap().id;
    let (status, _) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "holidays"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "names are unique, whatever the case");

    let (_, album) = json::<Album>(&router, "POST", &format!("/api/v1/albums/{id}/items"), t,
                                   Some(json!({"paths": [C, A, B, "dedup/nope.jpg"]}))).await;
    let album = album.unwrap();
    assert_eq!(album.count, 3, "unknown paths are ignored");
    assert_eq!(album.cover.as_deref(), Some(A), "no cover chosen: the best-rated, then oldest photo");
    assert_eq!((album.first.as_deref().map(|d| &d[..7]), album.last.as_deref().map(|d| &d[..7])),
               (Some("2023-05"), Some("2025-01")));

    let (_, page) = json::<MediaPage>(&router, "GET", &format!("/api/v1/albums/{id}/items"), t, None).await;
    assert_eq!(paths(&page.unwrap()), [A, B, C], "oldest first by default");
    json::<Album>(&router, "PATCH", &format!("/api/v1/albums/{id}"), t, Some(json!({"sort": "date_desc"}))).await;
    let (_, page) = json::<MediaPage>(&router, "GET", &format!("/api/v1/albums/{id}/items"), t, None).await;
    assert_eq!(paths(&page.unwrap()), [C, B, A]);
    let (_, album) = json::<Album>(&router, "POST", &format!("/api/v1/albums/{id}/order"), t,
                                   Some(json!({"paths": [B, C]}))).await;
    assert_eq!(album.unwrap().sort, cleanroom_api::AlbumSort::Manual);
    let (_, page) = json::<MediaPage>(&router, "GET", &format!("/api/v1/albums/{id}/items"), t, None).await;
    assert_eq!(paths(&page.unwrap()), [B, C, A], "the order set by hand, the rest after");

    let (status, _) = json::<Album>(&router, "PATCH", &format!("/api/v1/albums/{id}"), t,
                                    Some(json!({"cover": "dedup/elsewhere.jpg"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the cover must be in the album");
    let (_, album) = json::<Album>(&router, "PATCH", &format!("/api/v1/albums/{id}"), t,
                                   Some(json!({"cover": B, "name": "Summer"}))).await;
    let album = album.unwrap();
    assert_eq!((album.cover.as_deref(), album.name.as_str()), (Some(B), "Summer"));

    let (_, album) = json::<Album>(&router, "POST", &format!("/api/v1/albums/{id}/items/remove"), t,
                                   Some(json!({"paths": [B]}))).await;
    let album = album.unwrap();
    assert_eq!((album.count, album.cover.as_deref()), (2, Some(A)), "a removed cover falls back to the automatic one");
    let (status, _, _) = send(&router, "DELETE", &format!("/api/v1/albums/{id}"), t, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums", t, None).await;
    assert!(list.unwrap().is_empty());
    let (_, stats) = json::<cleanroom_api::LibraryStats>(&router, "GET", "/api/v1/stats", t, None).await;
    assert_eq!(stats.unwrap().media, 3, "removing an album never removes photos");
}

#[tokio::test]
async fn smart_albums_follow_their_search_and_list_orders() {
    let (_env, router, token) = library().await;
    let t = Some(token.as_str());
    let (_, recent) = json::<Album>(&router, "POST", "/api/v1/albums", t,
                                    Some(json!({"name": "Since 2024", "rules": {"kind": "image", "period": "202"}}))).await;
    let recent = recent.unwrap();
    assert_eq!((recent.kind.as_str(), recent.count), ("smart", 3));
    let (_, only_2024) = json::<Album>(&router, "PATCH", &format!("/api/v1/albums/{}", recent.id), t,
                                       Some(json!({"rules": {"period": "2024"}}))).await;
    assert_eq!(only_2024.unwrap().count, 1);
    let (_, page) = json::<MediaPage>(&router, "GET", &format!("/api/v1/albums/{}/items", recent.id), t, None).await;
    assert_eq!(paths(&page.unwrap()), [B]);
    let (status, _) = json::<Album>(&router, "POST", &format!("/api/v1/albums/{}/items", recent.id), t,
                                    Some(json!({"paths": [A]}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a smart album is edited through its rules");

    let (_, big) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "Alpha"}))).await;
    json::<Album>(&router, "POST", &format!("/api/v1/albums/{}/items", big.unwrap().id), t,
                  Some(json!({"paths": [A, B]}))).await;
    let names = |list: Vec<Album>| list.into_iter().map(|a| a.name).collect::<Vec<_>>();
    let (_, by_name) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums?order=name", t, None).await;
    assert_eq!(names(by_name.unwrap()), ["Alpha", "Since 2024"]);
    let (_, by_count) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums?order=count", t, None).await;
    assert_eq!(names(by_count.unwrap()), ["Alpha", "Since 2024"]);
    let (_, newest) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums?order=newest", t, None).await;
    assert_eq!(names(newest.unwrap()), ["Alpha", "Since 2024"], "both end in 2024");
}

#[tokio::test]
async fn guests_look_but_do_not_touch() {
    let (_env, router, token) = library().await;
    send(&router, "POST", "/api/v1/auth/users", Some(&token),
         Some(json!({"username": "guest", "password": "guest password!", "role": "guest"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "guest", "password": "guest password!"}))).await;
    let guest: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    let g = Some(guest.token.as_str());
    assert_eq!(send(&router, "GET", "/api/v1/albums", g, None).await.0, StatusCode::OK);
    assert_eq!(send(&router, "POST", "/api/v1/albums", g, Some(json!({"name": "Mine"}))).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn share_links_open_one_album_read_only() {
    let (_env, router, token) = library().await;
    let t = Some(token.as_str());
    let (_, album) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "Wedding"}))).await;
    let id = album.unwrap().id;
    json::<Album>(&router, "POST", &format!("/api/v1/albums/{id}/items"), t, Some(json!({"paths": [A, B]}))).await;

    let (status, _) = json::<Share>(&router, "POST", &format!("/api/v1/albums/{id}/shares"), t, Some(json!({"days": 0}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, share) = json::<Share>(&router, "POST", &format!("/api/v1/albums/{id}/shares"), t,
                                        Some(json!({"days": 7}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let share = share.unwrap();
    let link = share.token.clone().expect("the token is shown at creation");
    let (_, listed) = json::<Vec<Share>>(&router, "GET", &format!("/api/v1/albums/{id}/shares"), t, None).await;
    assert!(listed.unwrap()[0].token.is_none(), "and never again");

    // A visitor without an account.
    let (status, shared) = json::<SharedAlbum>(&router, "GET", &format!("/api/v1/shared/{link}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    let shared = shared.unwrap();
    assert_eq!((shared.name.as_str(), shared.items.len()), ("Wedding", 2));
    let (status, kind, _) = send(&router, "GET", &format!("/api/v1/shared/{link}/thumbnail?path={A}"), None, None).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"));
    let (status, _, _) = send(&router, "GET", &format!("/api/v1/shared/{link}/thumbnail?path={C}"), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "photos outside the album stay private");
    let (status, _, _) = send(&router, "GET", &format!("/api/v1/shared/{link}/thumbnail?path=../../etc/passwd"), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(send(&router, "GET", "/api/v1/stats", None, None).await.0, StatusCode::UNAUTHORIZED,
               "a link opens nothing else");
    assert_eq!(send(&router, "GET", "/api/v1/shared/not-a-token", None, None).await.0, StatusCode::NOT_FOUND);

    let (status, _, _) = send(&router, "POST", &format!("/api/v1/shares/{}/revoke", share.id), t, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(send(&router, "GET", &format!("/api/v1/shared/{link}"), None, None).await.0, StatusCode::NOT_FOUND);

    // With a password.
    let (_, protected) = json::<Share>(&router, "POST", &format!("/api/v1/albums/{id}/shares"), t,
                                       Some(json!({"days": 1, "password": "open sesame"}))).await;
    let protected = protected.unwrap();
    assert!(protected.has_password);
    let secret = protected.token.unwrap();
    assert_eq!(send(&router, "GET", &format!("/api/v1/shared/{secret}"), None, None).await.0, StatusCode::UNAUTHORIZED);
    let ask = |password: &'static str| {
        let router = router.clone();
        let uri = format!("/api/v1/shared/{secret}");
        async move {
            use axum::body::Body;
            use tower::ServiceExt;
            let request = axum::http::Request::get(uri).header("x-share-password", password).body(Body::empty()).unwrap();
            router.oneshot(request).await.unwrap().status()
        }
    };
    assert_eq!(ask("wrong guess").await, StatusCode::UNAUTHORIZED);
    assert_eq!(ask("open sesame").await, StatusCode::OK);
}

#[tokio::test]
async fn dashboard_routes_get_the_app_page() {
    let env = Env::new();
    let web = env.library.join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("index.html"), "<!doctype html><title>app</title>").unwrap();
    let mut state = cleanroom_server::open_with_models(&env.library, None, env.library.join(".cleanroom").join("test-models")).await.unwrap();
    state.web_root = Some(web);
    let router = cleanroom_server::router(std::sync::Arc::new(state));
    let (status, kind, body) = send(&router, "GET", "/s/some-share-token", None, None).await;
    assert_eq!((status, kind.starts_with("text/html")), (StatusCode::OK, true), "a share link is a page of the app");
    assert!(String::from_utf8(body).unwrap().contains("<title>app</title>"));
}

#[tokio::test]
async fn events_are_suggested_then_accepted_or_ignored_once() {
    let env = Env::new();
    for i in 0..12u64 {
        let minute = format!("2023:05:01 14:{:02}:00", i * 4);
        save_jpeg(&scene(100 + i), &env.source.join(format!("party{i}.jpg")), 90, Some(&exif(&minute)));
        let day = format!("2024:08:{:02} 11:00:00", 10 + i / 4);
        save_jpeg(&scene(200 + i), &env.source.join(format!("trip{i}.jpg")), 90, Some(&exif(&day)));
    }
    assert_eq!(run(&env.library, &env.source)["unique"], 24);
    cleanroom_core::catalog::Catalog::open(&env.library).unwrap().refresh(None, None, None).unwrap();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let t = Some(token.as_str());

    let (status, list) = json::<Vec<cleanroom_api::EventSuggestion>>(&router, "GET", "/api/v1/suggestions/events", t, None).await;
    assert_eq!(status, StatusCode::OK);
    let list = list.unwrap();
    assert_eq!(list.iter().map(|s| (s.name.as_str(), s.count)).collect::<Vec<_>>(),
               [("10 – 12 August 2024", 12), ("1 May 2023", 12)], "newest first");
    let (trip, party) = (list[0].id.clone(), list[1].id.clone());

    let (status, album) = json::<Album>(&router, "POST", "/api/v1/suggestions/events/accept", t,
                                        Some(json!({"id": party, "name": "Birthday"}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let album = album.unwrap();
    assert_eq!((album.name.as_str(), album.kind.as_str(), album.count), ("Birthday", "event", 12));
    assert!(album.cover.is_some());
    let (_, _, _) = send(&router, "POST", "/api/v1/suggestions/events/ignore", t, Some(json!({"id": trip}))).await;
    let (_, list) = json::<Vec<cleanroom_api::EventSuggestion>>(&router, "GET", "/api/v1/suggestions/events", t, None).await;
    assert!(list.unwrap().is_empty(), "a decision is remembered");
    assert_eq!(send(&router, "POST", "/api/v1/suggestions/events/accept", t, Some(json!({"id": party}))).await.0,
               StatusCode::NOT_FOUND, "accepted once only");
    // An event album is an ordinary album afterwards: its items can be changed.
    let (_, album) = json::<Album>(&router, "POST", &format!("/api/v1/albums/{}/items/remove", album.id), t,
                                   Some(json!({"paths": ["dedup/2023/05/party0.jpg"]}))).await;
    assert_eq!(album.unwrap().count, 11);
}

/// The desktop app reads the same catalogue with the engine: after the server added its album columns, adding to an
/// album, smart albums, album order and removal must keep working there.
#[tokio::test]
async fn the_desktop_engine_understands_server_albums() {
    use cleanroom_core::catalog::{Catalog, Query};
    let (env, router, token) = library().await;
    let t = Some(token.as_str());
    let (_, smart) = json::<Album>(&router, "POST", "/api/v1/albums", t,
                                   Some(json!({"name": "Recent", "rules": {"period": "202"}}))).await;
    let smart = smart.unwrap();
    let (_, manual) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "Picks"}))).await;
    let manual = manual.unwrap();
    json::<Album>(&router, "PATCH", &format!("/api/v1/albums/{}", manual.id), t, Some(json!({"sort": "date_desc"}))).await;
    json::<Share>(&router, "POST", &format!("/api/v1/albums/{}/shares", manual.id), t, Some(json!({"days": 3}))).await;

    let catalog = Catalog::open(&env.library).unwrap();
    catalog.add_to_album(manual.id, &[A, C]).expect("adding works on a catalogue with album positions");
    let paths = |items: Vec<cleanroom_core::catalog::MediaItem>| items.into_iter().map(|m| m.path).collect::<Vec<_>>();
    assert_eq!(paths(catalog.query(&Query { album: Some(manual.id), ..Query::default() }).unwrap()), [C, A],
               "the album's own order (newest first)");
    assert_eq!(paths(catalog.query(&Query { album: Some(smart.id), oldest_first: true, ..Query::default() }).unwrap()),
               [A, B, C], "a smart album shows what its search finds");
    assert_eq!(catalog.albums().unwrap(), [(manual.id, "Picks".to_string(), 2)], "smart albums take no photos by hand");
    assert_eq!(catalog.smart_albums().unwrap(), [(smart.id, "Recent".to_string(), 3)]);

    catalog.delete_album(manual.id).unwrap();
    let (_, list) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums", t, None).await;
    assert_eq!(list.unwrap().len(), 1);
    assert_eq!(send(&router, "GET", &format!("/api/v1/albums/{}/shares", manual.id), t, None).await.2, b"[]",
               "its share links went with it");
}

#[tokio::test]
async fn a_locked_album_hides_its_photos_until_its_password_is_given() {
    let (_env, router, token) = library().await;
    let t = Some(token.as_str());
    let (_, album) = json::<Album>(&router, "POST", "/api/v1/albums", t, Some(json!({"name": "Secret"}))).await;
    let id = album.unwrap().id;
    json::<Album>(&router, "POST", &format!("/api/v1/albums/{id}/items"), t, Some(json!({"paths": [A]}))).await;
    let total = |router: axum::Router, token: Option<String>| async move {
        let (_, _, body) = send(&router, "GET", "/api/v1/media", token.as_deref(), None).await;
        serde_json::from_slice::<MediaPage>(&body).unwrap().total
    };

    let (code, _, _) = send(&router, "POST", &format!("/api/v1/albums/{id}/password"), t, Some(json!({"password": "abc"}))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "too short");
    let (code, _, _) = send(&router, "POST", &format!("/api/v1/albums/{id}/password"), t, Some(json!({"password": "open sesame"}))).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
    assert_eq!(total(router.clone(), Some(token.clone())).await, 3, "whoever set the password has it open");
    send(&router, "POST", &format!("/api/v1/albums/{id}/lock"), t, None).await;

    // Locked: the album shows its name, not its photos, and its photos are gone from everywhere else.
    assert_eq!(total(router.clone(), Some(token.clone())).await, 2);
    let (_, list) = json::<Vec<Album>>(&router, "GET", "/api/v1/albums", t, None).await;
    let secret = list.unwrap().into_iter().find(|a| a.id == id).unwrap();
    assert!(secret.locked && secret.cover.is_none());
    assert_eq!(send(&router, "GET", &format!("/api/v1/albums/{id}/items"), t, None).await.0, StatusCode::LOCKED);
    for uri in [format!("/api/v1/thumbnail?path={A}"), format!("/api/v1/media/preview?path={A}"),
                format!("/api/v1/media/original?path={A}"), format!("/api/v1/media/details?path={A}")] {
        assert_eq!(send(&router, "GET", &uri, t, None).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(send(&router, "POST", &format!("/api/v1/albums/{id}/items"), t, Some(json!({"paths": [B]}))).await.0,
               StatusCode::LOCKED, "a locked album cannot be changed");

    // The wrong password, then the right one.
    assert_eq!(send(&router, "POST", &format!("/api/v1/albums/{id}/unlock"), t, Some(json!({"password": "nope"}))).await.0,
               StatusCode::UNAUTHORIZED);
    assert_eq!(send(&router, "POST", &format!("/api/v1/albums/{id}/unlock"), t, Some(json!({"password": "open sesame"}))).await.0,
               StatusCode::NO_CONTENT);
    let (_, page) = json::<MediaPage>(&router, "GET", &format!("/api/v1/albums/{id}/items"), t, None).await;
    assert_eq!(paths(&page.unwrap()), [A]);
    assert_eq!(total(router.clone(), Some(token.clone())).await, 3);

    // Unlocking is per person: another account still does not see the photo.
    send(&router, "POST", "/api/v1/auth/users", t,
         Some(json!({"username": "member", "password": "member password!", "role": "member"}))).await;
    let (_, _, body) = send(&router, "POST", "/api/v1/auth/login", None,
                            Some(json!({"username": "member", "password": "member password!"}))).await;
    let member: cleanroom_api::SessionToken = serde_json::from_slice(&body).unwrap();
    assert_eq!(total(router.clone(), Some(member.token.clone())).await, 2);
    assert_eq!(send(&router, "GET", &format!("/api/v1/thumbnail?path={A}"), Some(&member.token), None).await.0,
               StatusCode::NOT_FOUND);

    // Removing the password, while open.
    let (code, _, _) = send(&router, "POST", &format!("/api/v1/albums/{id}/password"), t, Some(json!({"password": null}))).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
    assert_eq!(total(router.clone(), Some(member.token.clone())).await, 3);
    let (_, album) = json::<Album>(&router, "GET", &format!("/api/v1/albums/{id}"), t, None).await;
    assert!(!album.unwrap().locked);
}
