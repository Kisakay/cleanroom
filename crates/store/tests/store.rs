//! The same store behaviour on SQLite and PostgreSQL.
//!
//! The PostgreSQL run needs `CLEANROOM_TEST_POSTGRES_URL` (a server where the test user may create databases;
//! `dev/check.sh` starts a throwaway one when PostgreSQL is installed). Each test gets its own database.

use cleanroom_api::{MediaKind, MediaQuery, Sort, MAX_PAGE};
use cleanroom_store::{Backend, Store};

async fn seed(store: &Store) {
    let rows = [
        ("dedup/2024/07/a.jpg", "image", 100, Some("2024-07-14 10:00:00"), 1),
        ("dedup/2023/01/b.jpg", "image", 200, Some("2023-01-02 08:00:00"), 0),
        ("dedup/2025/03/c.mp4", "video", 5000, Some("2025-03-01 12:00:00"), 0),
        ("dedup/unknown-date/d.png", "image", 50, None, 1),
    ];
    for (path, kind, size, date, favorite) in rows {
        sqlx::query("INSERT INTO media(path, kind, size, date, favorite) VALUES($1, $2, $3, $4, $5)")
            .bind(path)
            .bind(kind)
            .bind(size as i64)
            .bind(date)
            .bind(favorite as i64)
            .execute(store.pool())
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO albums(name) VALUES($1)").bind("Holidays").execute(store.pool()).await.unwrap();
    sqlx::query("INSERT INTO pairs(keep_sha, keep_path, other_sha, other_path, reason, status)
                 VALUES('k', 'dedup/2024/07/a.jpg', 'o', 'duplicates/a.jpg', 'visual', 'pending')")
        .execute(store.pool())
        .await
        .unwrap();
}

async fn suite(store: Store) {
    store.migrate().await.unwrap();
    store.migrate().await.unwrap(); // a second run applies nothing
    seed(&store).await;

    let stats = store.stats().await.unwrap();
    assert_eq!((stats.media, stats.images, stats.videos), (4, 3, 1));
    assert_eq!((stats.favorites, stats.undated, stats.bytes), (2, 1, 5350));
    assert_eq!((stats.albums, stats.pending_review), (1, 1));

    let newest = store.media_page(&MediaQuery::default()).await.unwrap();
    let paths: Vec<&str> = newest.items.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, ["dedup/2025/03/c.mp4", "dedup/2024/07/a.jpg", "dedup/2023/01/b.jpg", "dedup/unknown-date/d.png"],
               "newest first, undated last");
    assert_eq!(newest.total, 4);
    assert!(newest.items[1].favorite && !newest.items[2].favorite);

    let oldest = store.media_page(&MediaQuery { sort: Sort::OldestFirst, ..MediaQuery::default() }).await.unwrap();
    assert_eq!(oldest.items[0].path, "dedup/2023/01/b.jpg");
    assert_eq!(oldest.items[3].path, "dedup/unknown-date/d.png", "undated stays last");

    let videos = store.media_page(&MediaQuery { kind: Some(MediaKind::Video), ..MediaQuery::default() }).await.unwrap();
    assert_eq!((videos.total, videos.items.len()), (1, 1));
    assert_eq!(videos.items[0].size, Some(5000));

    let favourites = store.media_page(&MediaQuery { favorite: Some(true), ..MediaQuery::default() }).await.unwrap();
    assert_eq!(favourites.total, 2);
    assert!(favourites.items.iter().all(|m| m.favorite));

    let page = store.media_page(&MediaQuery { offset: 1, limit: Some(2), ..MediaQuery::default() }).await.unwrap();
    assert_eq!((page.total, page.offset, page.items.len()), (4, 1, 2));
    assert_eq!(page.items[0].path, "dedup/2024/07/a.jpg");
    let clamped = store.media_page(&MediaQuery { limit: Some(MAX_PAGE * 10), offset: -5, ..MediaQuery::default() })
        .await
        .unwrap();
    assert_eq!((clamped.items.len(), clamped.offset), (4, 0));

    // Accounts, devices, sessions and challenges.
    assert_eq!(store.user_count().await.unwrap(), 0);
    let user = store.create_user("owner", "$argon2id$hash", "owner", "2026-01-01T00:00:00Z").await.unwrap();
    assert_eq!(store.user_by_name("owner").await.unwrap().unwrap().id, user);
    assert!(store.use_totp_step(user, 10).await.unwrap());
    assert!(!store.use_totp_step(user, 10).await.unwrap(), "a TOTP step is accepted once");
    assert!(store.use_totp_step(user, 11).await.unwrap());
    let device = store.create_device(user, "Phone", "key", "read", "2026-01-01T00:00:00Z").await.unwrap();
    store.create_session("hash-a", user, Some(device), "read", "2026-01-01T00:00:00Z", "2026-01-01T01:00:00Z")
        .await
        .unwrap();
    assert!(store.session("hash-a", "2026-01-01T00:30:00Z").await.unwrap().is_some());
    assert!(store.session("hash-a", "2026-01-01T02:00:00Z").await.unwrap().is_none(), "expired");
    store.create_challenge("nonce", device, "2026-01-01T00:01:00Z", "2026-01-01T00:00:00Z").await.unwrap();
    assert!(!store.take_challenge("nonce", device + 1, "2026-01-01T00:00:10Z").await.unwrap(), "other device");
    assert!(store.take_challenge("nonce", device, "2026-01-01T00:00:10Z").await.unwrap());
    assert!(!store.take_challenge("nonce", device, "2026-01-01T00:00:20Z").await.unwrap(), "used once");
    assert!(store.revoke_device(device, user, "2026-01-01T00:40:00Z").await.unwrap());
    assert!(store.session("hash-a", "2026-01-01T00:45:00Z").await.unwrap().is_none(), "revoked device");
    store.audit("2026-01-01T00:00:00Z", Some(user), "login", None).await.unwrap();
    assert_eq!(store.audit_log(10).await.unwrap()[0].action, "login");

    assert_eq!(store.setting("layout").await.unwrap(), None);
    store.set_setting("layout", "month").await.unwrap();
    store.set_setting("layout", "day").await.unwrap();
    assert_eq!(store.setting("layout").await.unwrap().as_deref(), Some("day"));

    // An album sorted by date, path, file name and size.
    let album = store.create_album("Sorted", None, None).await.unwrap();
    let all: Vec<String> = ["dedup/2024/07/a.jpg", "dedup/2023/01/b.jpg", "dedup/2025/03/c.mp4", "dedup/unknown-date/d.png"]
        .map(String::from).to_vec();
    store.add_to_album(album, &all).await.unwrap();
    let order = |sort: cleanroom_api::AlbumSort| {
        let store = &store;
        async move {
            let update = cleanroom_api::UpdateAlbum { sort: Some(sort), ..Default::default() };
            store.update_album(album, &update).await.unwrap();
            let page = store.album_items(album, 0, 10).await.unwrap().unwrap();
            page.items.iter().map(|m| m.path.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>()
        }
    };
    assert_eq!(order(cleanroom_api::AlbumSort::DateDesc).await, ["c.mp4", "a.jpg", "b.jpg", "d.png"]);
    assert_eq!(order(cleanroom_api::AlbumSort::DateAsc).await, ["b.jpg", "a.jpg", "c.mp4", "d.png"]);
    assert_eq!(order(cleanroom_api::AlbumSort::Name).await, ["b.jpg", "a.jpg", "c.mp4", "d.png"]);
    assert_eq!(order(cleanroom_api::AlbumSort::FileName).await, ["a.jpg", "b.jpg", "c.mp4", "d.png"]);
    assert_eq!(order(cleanroom_api::AlbumSort::Largest).await, ["c.mp4", "b.jpg", "a.jpg", "d.png"]);

    // Text read in photos: what is left to read, then a search, case-insensitive, every term required.
    assert_eq!(store.unread_ocr("ocr", 10).await.unwrap().len(), 3, "images only");
    let texts = [("dedup/2024/07/a.jpg", "Boulangerie du Port\nOuvert le dimanche"), ("dedup/2023/01/b.jpg", "MENU 100% bio"),
                 ("dedup/unknown-date/d.png", "")];
    let texts: Vec<(String, String)> = texts.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
    store.put_ocr("ocr", &texts, "2026-12-23T00:00:00Z").await.unwrap();
    assert!(store.unread_ocr("ocr", 10).await.unwrap().is_empty());
    assert_eq!(store.ocr_progress("ocr").await.unwrap(), (3, 3, 2));
    let found = |terms: &[&str]| {
        let store = &store;
        let terms: Vec<String> = terms.iter().map(|t| t.to_string()).collect();
        async move { store.ocr_matches(&terms, 10).await.unwrap() }
    };
    assert_eq!(found(&["boulangerie"]).await, ["dedup/2024/07/a.jpg"]);
    assert_eq!(found(&["menu"]).await, ["dedup/2023/01/b.jpg"]);
    assert_eq!(found(&["port", "dimanche"]).await, ["dedup/2024/07/a.jpg"]);
    assert!(found(&["port", "menu"]).await.is_empty());
    assert_eq!(found(&["100%"]).await, ["dedup/2023/01/b.jpg"], "% is a character, not a wildcard");
    assert!(found(&["0%b"]).await.is_empty());
    assert_eq!(store.ocr_text("dedup/2023/01/b.jpg").await.unwrap().as_deref(), Some("MENU 100% bio"));
    assert_eq!(store.ocr_text("dedup/unknown-date/d.png").await.unwrap(), None);
    store.close().await;
}

#[tokio::test]
async fn sqlite_store() {
    let folder = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", folder.path().join("catalogue.sqlite").display());
    let store = Store::connect(&url).await.unwrap();
    assert_eq!(store.backend(), Backend::Sqlite);
    suite(store).await;
}

#[tokio::test]
async fn postgres_store() {
    let Ok(admin_url) = std::env::var("CLEANROOM_TEST_POSTGRES_URL") else {
        eprintln!("skipped: CLEANROOM_TEST_POSTGRES_URL is not set");
        return;
    };
    let name = format!("cleanroom_test_{:016x}", fastrand::u64(..));
    let admin = Store::connect(&admin_url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(admin.pool()).await.unwrap();
    let base = admin_url.rsplit_once('/').map(|(base, _)| base).unwrap();
    let store = Store::connect(&format!("{base}/{name}")).await.unwrap();
    assert_eq!(store.backend(), Backend::Postgres);
    suite(store).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}"))).execute(admin.pool()).await.unwrap();
    admin.close().await;
}

#[test]
fn backend_from_url() {
    assert_eq!("sqlite:///x.sqlite".parse::<Backend>().unwrap(), Backend::Sqlite);
    assert_eq!("postgres://u@h/db".parse::<Backend>().unwrap(), Backend::Postgres);
    assert_eq!("postgresql://u@h/db".parse::<Backend>().unwrap(), Backend::Postgres);
    assert!("mysql://u@h/db".parse::<Backend>().is_err());
}
