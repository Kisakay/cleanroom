//! The daily upkeep: integrity check, expired sessions, catalogue copies.

mod support;

use axum::http::StatusCode;
use cleanroom_testkit::*;
use support::*;

#[tokio::test]
async fn upkeep_checks_cleans_and_copies_the_catalogue() {
    let env = Env::new();
    let (state, router) = app(&env.library).await;
    let token = owner_token(&router, &state).await;
    let owner = state.store.user_by_name(OWNER).await.unwrap().unwrap();
    // A session that ended yesterday.
    let past = cleanroom_server::auth::utc(-chrono::Duration::days(1));
    state.store.create_session("expired-hash", owner.id, None, "read", &past, &past).await.unwrap();
    // No check yet: /health says nothing about the catalogue.
    assert!(!send(&router, "GET", "/api/v1/health", None, None).await.2.windows(9).any(|w| w == b"catalogue"));

    cleanroom_server::housekeeping::run(&state).await;

    let far = cleanroom_server::auth::utc(-chrono::Duration::days(3650));
    assert!(state.store.session("expired-hash", &far).await.unwrap().is_none(), "the expired session is gone");
    // The owner's live session is untouched.
    assert_eq!(send(&router, "GET", "/api/v1/stats", Some(&token), None).await.0, StatusCode::OK);
    let copies: Vec<_> = std::fs::read_dir(cleanroom_server::housekeeping::backups(&env.library)).unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert!(copies[0].starts_with("catalogue-") && copies[0].ends_with(".sqlite"));
    // The copy is a working catalogue.
    let copy = cleanroom_store::Store::connect(&format!(
        "sqlite://{}", cleanroom_server::housekeeping::backups(&env.library).join(&copies[0]).display())).await.unwrap();
    assert_eq!(copy.quick_check().await.unwrap(), "ok");
    assert!(copy.user_by_name(OWNER).await.unwrap().is_some());

    let (_, _, body) = send(&router, "GET", "/api/v1/health", None, None).await;
    let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["catalogue"], "ok");
    // Run again the same day: no second copy (opening the copy above added its own -wal and -shm files).
    cleanroom_server::housekeeping::run(&state).await;
    let copies = std::fs::read_dir(cleanroom_server::housekeeping::backups(&env.library)).unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".sqlite")).count();
    assert_eq!(copies, 1);
}
