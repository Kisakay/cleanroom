//! Settings, pause and resume, import filters, date suggestions, undo, cleanup and library merging.
mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use cleanroom::core::catalog::{merge_library, Catalog, Query};
use cleanroom::core::sorter::{PhotoSorter, SorterOptions};
use cleanroom::core::util::{silent_callback, Flag};

fn settings(library: &Path, values: &[(&str, &str)]) {
    let sorter = sorter(library);
    for (key, value) in values {
        sorter.set_setting(key, value).unwrap();
    }
}

#[test]
fn pause_and_resume() {
    let env = Env::new();
    for i in 0..3 {
        save(&scene(i), &env.source.join(format!("{i}.jpg")));
    }
    let pause = Flag::new();
    pause.set();
    let (library, source, flag) = (env.library.clone(), env.source.clone(), pause.clone());
    let worker = std::thread::spawn(move || {
        let mut sorter =
            PhotoSorter::with_options(&library, SorterOptions { pause: flag, ..SorterOptions::default() }).unwrap();
        sorter.process(&source, false, false, false, false).unwrap()
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!worker.is_finished());
    assert!(files(&env.library.join("dedup")).is_empty()); // paused: nothing copied
    pause.clear();
    let result = worker.join().unwrap();
    assert_eq!(result["unique"], 3, "{result:#}");
}

#[test]
fn import_filters() {
    let env = Env::new();
    let source = &env.source;
    mkdir(&source.join("WhatsApp Stickers"));
    save(&scene(1), &source.join("WhatsApp Stickers/s.jpg"));
    save(&scene_sized(2, (32, 32)), &source.join("icon.png"));
    save_jpeg(&scene(3), &source.join("photo.jpg"), 95, None);
    write(&source.join("clip.mp4"), [b'x'; 2000]);
    settings(&env.library, &[("exclude_patterns", "*sticker*; cache"), ("min_kb", "5"), ("import_videos", "0")]);
    let result = run(&env.library, source);
    assert_eq!(result["ignored"], 3, "{result:#}");
    assert_eq!(result["unique"], 1, "{result:#}");
    assert_eq!(files(&env.library.join("dedup")), ["unknown-date/photo.jpg"]);
}

#[test]
fn suggest_and_apply_dates() {
    let env = Env::new();
    let trip = env.dir("trip");
    for i in 0..3 {
        save_jpeg(&scene(i), &trip.join(format!("a{i}.jpg")), 75, Some(&exif(&format!("2021:07:1{i} 10:00:00"))));
    }
    save(&scene(9), &trip.join("no_info.png"));
    run(&env.library, &trip);
    let mut sorter = sorter(&env.library);
    let suggestions = sorter.suggest_dates().unwrap();
    let flat: Vec<(&str, &str, &str)> =
        suggestions.iter().map(|s| (s.path.as_str(), s.date.as_str(), s.origin.as_str())).collect();
    assert_eq!(flat, [("dedup/unknown-date/no_info.png", "2021-07-11", "3 photo(s) from the same folder")]);
    assert_eq!(sorter.apply_dates(&suggestions)["dated"], 1);
    drop(sorter);
    assert!(files(&env.library.join("dedup")).contains(&"2021/07/no_info.png".to_string()));
}

#[test]
fn undo_last_dedup() {
    let env = Env::new();
    let image = scene(2);
    save_jpeg(&image, &env.source.join("holidays.jpg"), 95, None);
    save_jpeg(&resize(&image, 800, 600), &env.source.join("holidays_wa.jpg"), 55, None);
    run_with(&env.library, &env.source, sensitivity("exact"));
    let before = files(&env.library.join("dedup"));
    let mut sorter = sorter(&env.library);
    assert_eq!(sorter.dedup_library(true).unwrap()["applied_count"], 1);
    assert_ne!(files(&env.library.join("dedup")), before);
    let result = sorter.undo_dedup(None).unwrap();
    assert_eq!(result["restored"], 1, "{result:#}");
    assert_eq!(sorter.dedup_library(false).unwrap()["similar"], 1); // the pair is up for review again
    drop(sorter);
    assert_eq!(files(&env.library.join("dedup")), before);
    assert!(files(&env.library.join("duplicates")).is_empty());
}

#[test]
fn orphan_json_cleanup() {
    let env = Env::new();
    save(&scene(1), &env.source.join("a.jpg"));
    run(&env.library, &env.source);
    let folder = env.library.join("dedup/unknown-date");
    write(&folder.join("a.jpg.supplemental-metadata.json"), "{}");
    write(&folder.join("gone.jpg.supplemental-metadata.json"), "{}");
    write(&folder.join("a.jpg.1.supplemental-metadata.json"), "{}");
    let result = sorter(&env.library).clean_cache().unwrap();
    assert_eq!(result["removed"]["orphan JSON"], 1, "{result:#}");
    assert!(!folder.join("gone.jpg.supplemental-metadata.json").exists());
    assert!(folder.join("a.jpg.1.supplemental-metadata.json").exists());
}

#[test]
fn merge_library_keeps_favourites_and_albums() {
    let env = Env::new();
    let other = env.path().join("Database");
    mkdir(&other.join("inbox"));
    save_jpeg(&scene(1), &other.join("inbox/x.jpg"), 75, Some(&exif("2020:01:01 10:00:00")));
    save_jpeg(&scene(2), &other.join("inbox/y.jpg"), 75, Some(&exif("2020:01:02 10:00:00")));
    run(&other, &other.join("inbox"));
    {
        let mut old = Catalog::open(&other).unwrap();
        old.refresh(None, None, None).unwrap();
        old.set_favorite("dedup/2020/01/x.jpg", true).unwrap();
        let album = old.create_album("Christmas at Zoë's").unwrap();
        old.add_to_album(album, &["dedup/2020/01/y.jpg"]).unwrap();
    }
    let result = merge_library(&env.library, &other, silent_callback(), Flag::new(), "normal").unwrap();
    assert_eq!(result["unique"], 2, "{result:#}");
    assert_eq!(result["favourites"], 1, "{result:#}");
    assert_eq!(result["album_items"], 1, "{result:#}");
    {
        let catalog = Catalog::open(&env.library).unwrap();
        let favourites: Vec<String> = catalog.query(&Query { favorites: true, ..Query::default() }).unwrap()
            .into_iter().map(|r| r.path).collect();
        assert_eq!(favourites, ["dedup/2020/01/x.jpg"]);
        let albums = catalog.albums().unwrap();
        assert_eq!((albums[0].1.as_str(), albums[0].2), ("Christmas at Zoë's", 1));
    }
    let last: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(env.library.join(".cleanroom/last-import.json")).unwrap()).unwrap();
    assert_eq!(last["unique"], 2);
    std::fs::remove_dir_all(other.join("inbox")).unwrap();
}
