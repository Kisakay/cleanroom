//! Gallery catalogue: indexing, search and filters.

use std::process::Command;

use cleanroom_testkit::*;
use cleanroom_core::catalog::{find_dcim, write_map, Catalog, MediaItem, Query};
use cleanroom_core::video::video_frame;

fn indexed(env: &Env) -> Catalog {
    let source = &env.source;
    save_jpeg(&scene(1), &source.join("paris.jpg"), 75, Some(&exif("2023:05:14 10:00:00").gps(48.8584, 2.2945)));
    save_jpeg(&scene(2), &source.join("beach.jpg"), 75, Some(&exif("2022:08:01 16:00:00").model("iPhone 14")));
    save(&scene(3), &source.join("undated.png"));
    run(&env.library, source);
    let mut catalog = Catalog::open(&env.library).unwrap();
    assert_eq!(catalog.refresh(None, None, None).unwrap(), 3);
    catalog
}

fn paths(rows: Vec<MediaItem>) -> Vec<String> {
    rows.into_iter().map(|r| r.path).collect()
}

#[test]
fn chronological_query_and_filters() {
    let env = Env::new();
    let mut indexed = indexed(&env);
    let q = |query: Query| indexed.query(&query).unwrap();
    let names: Vec<String> =
        q(Query::default()).into_iter().map(|r| r.path.rsplit('/').next().unwrap().to_string()).collect();
    assert_eq!(names, ["paris.jpg", "beach.jpg", "undated.png"]); // newest first, undated last
    assert_eq!(paths(q(Query { text: "beach".into(), ..Query::default() })), ["dedup/2022/08/beach.jpg"]);
    assert_eq!(q(Query { camera: Some("google iphone 14".into()), ..Query::default() }).len(), 1);
    assert_eq!(q(Query { gps: true, ..Query::default() }).len(), 1);
    assert_eq!(q(Query { period: Some("2023-05".into()), ..Query::default() }).len(), 1);
    assert_eq!(q(Query { period: Some("unknown".into()), ..Query::default() }).len(), 1);
    assert!(q(Query { kind: Some("video".into()), ..Query::default() }).is_empty());
    // A search by content: only the photos found, best match first, other filters still applying.
    let found = |paths: &[&str]| Some(paths.iter().map(|p| p.to_string()).collect::<Vec<_>>());
    let ranked = q(Query { ranked: found(&["dedup/2022/08/beach.jpg", "dedup/2023/05/paris.jpg"]), ..Query::default() });
    assert_eq!(paths(ranked), ["dedup/2022/08/beach.jpg", "dedup/2023/05/paris.jpg"]);
    let with_gps = q(Query { ranked: found(&["dedup/2022/08/beach.jpg", "dedup/2023/05/paris.jpg"]), gps: true,
                             ..Query::default() });
    assert_eq!(paths(with_gps), ["dedup/2023/05/paris.jpg"]);
    assert!(q(Query { ranked: found(&[]), ..Query::default() }).is_empty());
    // Text read in the photos (by the server's OCR job): none before the table exists, then found by its words.
    assert!(q(Query { ocr: vec!["boulangerie".into()], ..Query::default() }).is_empty());
    {
        let db = rusqlite::Connection::open(env.library.join(".cleanroom").join("catalogue.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE ocr_text (path TEXT NOT NULL, model TEXT NOT NULL, text TEXT NOT NULL, created TEXT NOT NULL,
                                    PRIMARY KEY(path, model));
             INSERT INTO ocr_text VALUES ('dedup/2022/08/beach.jpg', 'm', 'Boulangerie du Port', 't'),
                                         ('dedup/2023/05/paris.jpg', 'm', 'Tour Eiffel 100%', 't');").unwrap();
    }
    let ocr = |terms: &[&str]| terms.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    assert_eq!(paths(q(Query { ocr: ocr(&["boulangerie"]), ..Query::default() })), ["dedup/2022/08/beach.jpg"]);
    assert_eq!(paths(q(Query { ocr: ocr(&["du port", "boulangerie"]), ..Query::default() })), ["dedup/2022/08/beach.jpg"]);
    assert!(q(Query { ocr: ocr(&["boulangerie", "eiffel"]), ..Query::default() }).is_empty());
    assert_eq!(paths(q(Query { ocr: ocr(&["100%"]), ..Query::default() })), ["dedup/2023/05/paris.jpg"]);
    assert!(q(Query { ocr: ocr(&["eiffel"]), gps: false, kind: Some("video".into()), ..Query::default() }).is_empty());
    let periods = indexed.periods().unwrap();
    assert!(periods.contains(&("2023".into(), 1)) && periods.contains(&("unknown".into(), 1)), "{periods:?}");
    assert_eq!(indexed.refresh(None, None, None).unwrap(), 0); // nothing changed
}

#[test]
fn favorites_and_albums_follow_moves() {
    let env = Env::new();
    let mut indexed = indexed(&env);
    let path = "dedup/unknown-date/undated.png";
    indexed.set_favorite(path, true).unwrap();
    let album = indexed.create_album("Holidays").unwrap();
    indexed.add_to_album(album, &[path]).unwrap();
    let new = sorter(&env.library).set_date(path, "2020-02-02", false).unwrap();
    indexed.refresh(None, None, None).unwrap();
    assert_eq!(paths(indexed.query(&Query { favorites: true, ..Query::default() }).unwrap()), std::slice::from_ref(&new));
    assert_eq!(paths(indexed.query(&Query { album: Some(album), ..Query::default() }).unwrap()), std::slice::from_ref(&new));
    assert_eq!(indexed.albums().unwrap(), [(album, "Holidays".to_string(), 1)]);
    indexed.delete_album(album).unwrap();
    assert!(indexed.albums().unwrap().is_empty());
    assert!(env.library.join(&new).is_file());
}

#[test]
fn map_contains_markers() {
    let env = Env::new();
    let indexed = indexed(&env);
    let page = std::fs::read_to_string(write_map(&env.library, &indexed.locations().unwrap(), None).unwrap()).unwrap();
    assert!(page.contains("paris.jpg") && page.contains("48.858") && page.contains("leaflet@1.9.4"));
}

#[test]
fn find_dcim_on_mounts() {
    let env = Env::new();
    let tmp = env.path();
    mkdir(&tmp.join("SD/DCIM/100CANON"));
    mkdir(&tmp.join("phone/Internal storage/DCIM/Camera"));
    mkdir(&tmp.join("usb/documents"));
    let found = find_dcim(Some(vec![tmp.join("SD"), tmp.join("phone"), tmp.join("usb")]), 2);
    assert_eq!(found, [tmp.join("SD/DCIM"), tmp.join("phone/Internal storage/DCIM")]);
}

#[test]
fn video_thumbnail() {
    if !ffmpeg() {
        eprintln!("ffmpeg missing: test skipped");
        return;
    }
    let env = Env::new();
    let video = env.path().join("clip.mp4");
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=2:size=320x240:rate=10",
               "-pix_fmt", "yuv420p"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(video_frame(&video, &env.path().join("thumb.jpg"), 640));
}

#[test]
fn backup_is_incremental_and_never_deletes() {
    let env = Env::new();
    let _indexed = indexed(&env);
    let target = env.path().join("backup");
    let mut sorter = sorter(&env.library);
    let first = sorter.backup(&target, false).unwrap();
    write(&target.join("dedup/keep_me.jpg"), b"x");
    let second = sorter.backup(&target, false).unwrap();
    drop(sorter);
    assert_eq!(first["copied"], 3, "{first:#}");
    assert_eq!(second["copied"], 0, "{second:#}");
    assert_eq!(second["skipped"], 3, "{second:#}");
    assert!(target.join("dedup/keep_me.jpg").is_file());
    assert_eq!(second["extra"], 1);
    assert!(target.join("catalogue-cleanroom.sqlite").is_file());
    let backed: std::collections::HashSet<String> = files(&target.join("dedup")).into_iter().collect();
    assert!(files(&env.library.join("dedup")).iter().all(|f| backed.contains(f)));
}
