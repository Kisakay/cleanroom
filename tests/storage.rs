//! Storage statistics, compaction, cache cleanup and deletion.
mod common;

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use common::*;
use cleanroom::core::sorter::PhotoSorter;
use cleanroom::core::util::{override_disk_usage, DiskUsage};

fn sorter_with(library: &Path, settings: &[(&str, &str)]) -> PhotoSorter {
    let sorter = sorter(library);
    for (key, value) in settings {
        sorter.set_setting(key, value).unwrap();
    }
    sorter
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (a, b) = (std::fs::metadata(a).unwrap(), std::fs::metadata(b).unwrap());
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn identical_pair(source: &Path) {
    save_jpeg(&scene(1), &source.join("A.jpg"), 90, Some(&exif("2022:02:03 04:05:06")));
    copy(&source.join("A.jpg"), &source.join("A_copy.jpg"));
}

fn imports(library: &Path) -> i64 {
    let db = rusqlite::Connection::open(library.join(".cleanroom/catalogue.sqlite")).unwrap();
    db.query_row("SELECT COUNT(*) FROM imports", [], |r| r.get(0)).unwrap()
}

#[test]
fn identical_duplicates_are_hardlinked() {
    let env = Env::new();
    identical_pair(&env.source);
    let result = run(&env.library, &env.source);
    let (original, double) = (env.library.join("dedup/2022/02/A.jpg"), env.library.join("duplicates/2022/02/A_copy.jpg"));
    assert!(same_file(&original, &double));
    assert_eq!(result["saved_bytes"], std::fs::metadata(&double).unwrap().len(), "{result:#}");
}

#[test]
fn skip_identical_keeps_no_copy_and_no_reimport() {
    let env = Env::new();
    identical_pair(&env.source);
    drop(sorter_with(&env.library, &[("skip_identical", "1")]));
    let result = run(&env.library, &env.source);
    assert_eq!(result["duplicates"], 1, "{result:#}");
    assert!(files(&env.library.join("duplicates")).is_empty());
    assert_eq!(run(&env.library, &env.source)["processed"], 0);
}

#[test]
fn rename_by_date_setting() {
    let env = Env::new();
    save_jpeg(&scene(1), &env.source.join("IMG_1234.jpg"), 90, Some(&exif("2022:02:03 04:05:06")));
    drop(sorter_with(&env.library, &[("rename", "1")]));
    run(&env.library, &env.source);
    assert_eq!(files(&env.library.join("dedup")), ["2022/02/2022-02-03_04-05-06.jpg"]);
}

#[test]
fn simulation_changes_nothing() {
    let env = Env::new();
    identical_pair(&env.source);
    let image = scene(3);
    save_jpeg(&image, &env.source.join("B.jpg"), 95, None);
    save_jpeg(&resize(&image, 800, 600), &env.source.join("B_small.jpg"), 60, None);
    let mut sorter = sorter(&env.library);
    let before = imports(&env.library);
    let result = sorter.simulate(&env.source).unwrap();
    drop(sorter);
    assert_eq!(result["dry_run"], true, "{result:#}");
    assert_eq!(result["unique"], 2, "{result:#}");
    assert_eq!(result["duplicates"], 2, "{result:#}");
    assert!(result["needed_bytes"].as_u64().unwrap() > 0 && result["free_bytes"].as_u64().unwrap() > 0);
    assert!(files(&env.library.join("dedup")).is_empty() && files(&env.library.join("duplicates")).is_empty());
    assert_eq!(imports(&env.library), before);
    assert_eq!(run(&env.library, &env.source)["unique"], 2); // the real import happens afterwards
}

#[test]
fn import_refuses_when_disk_is_full() {
    let env = Env::new();
    save(&scene(1), &env.source.join("A.jpg"));
    override_disk_usage(Some(DiskUsage { total: 100, free: 1 }));
    let outcome = try_run_with(&env.library, &env.source, Run::default());
    override_disk_usage(None);
    let error = outcome.expect_err("the import should have been refused");
    assert!(error.to_string().contains("Not enough disk space"), "{error:#}");
    assert!(files(&env.library.join("dedup")).is_empty());
}

#[test]
fn compact_existing_duplicates() {
    let env = Env::new();
    identical_pair(&env.source);
    drop(sorter_with(&env.library, &[("hardlinks", "0")]));
    run(&env.library, &env.source);
    let original = env.library.join("dedup/2022/02/A.jpg");
    let double = env.library.join("duplicates/2022/02/A_copy.jpg");
    assert!(!same_file(&original, &double));
    let mut sorter = sorter(&env.library);
    let result = sorter.compact_duplicates().unwrap();
    let stats = sorter.storage_stats(20).unwrap();
    drop(sorter);
    assert_eq!(result["linked"], 1, "{result:#}");
    assert_eq!(result["saved_bytes"], std::fs::metadata(&double).unwrap().len());
    assert!(same_file(&original, &double));
    assert_eq!(stats["linked_duplicates"], 1, "{stats:#}");
    assert_eq!(stats["folders"]["duplicates"]["real_bytes"], 0, "{stats:#}");
    assert!(stats["years"]["2022"].as_u64().unwrap() > 0, "{stats:#}");
    assert_eq!(stats["biggest"][0]["path"], "dedup/2022/02/A.jpg", "{stats:#}");
}

#[test]
fn clean_cache() {
    let env = Env::new();
    save(&scene(1), &env.source.join("A.jpg"));
    run(&env.library, &env.source);
    let thumbs = env.library.join(".cleanroom/thumbnails");
    mkdir(&thumbs);
    write(&thumbs.join("orphan.jpg"), [b'x'; 100]);
    write(&env.library.join("dedup/old.jpg.partial-copy"), [b'x'; 50]);
    mkdir(&env.library.join("dedup/empty/nested"));
    let result = sorter(&env.library).clean_cache().unwrap();
    assert_eq!(result["removed"]["thumbnails"], 1, "{result:#}");
    assert_eq!(result["removed"]["temporary"], 1, "{result:#}");
    assert_eq!(result["removed"]["empty folders"], 2, "{result:#}");
    assert_eq!(files(&env.library.join("dedup")), ["unknown-date/A.jpg"]);
}

#[test]
fn deleted_photo_is_never_reimported() {
    let env = Env::new();
    save(&scene(1), &env.source.join("A.jpg"));
    copy(&env.source.join("A.jpg"), &env.source.join("A_copy.jpg"));
    run(&env.library, &env.source);
    let result = sorter(&env.library).delete_media(&["dedup/unknown-date/A.jpg".to_string()], true).unwrap();
    assert_eq!(result["deleted"], 1, "{result:#}");
    assert!(files(&env.library.join("dedup")).is_empty() && files(&env.library.join("duplicates")).is_empty());
    let again = env.dir("again");
    copy(&env.source.join("A.jpg"), &again.join("A_back.jpg"));
    assert_eq!(run(&env.library, &again)["rejected"], 1);
    assert!(files(&env.library.join("dedup")).is_empty());
    let sorter = sorter(&env.library);
    assert_eq!(sorter.forget_rejected().unwrap(), 1);
    let history = sorter.import_history(100).unwrap();
    drop(sorter);
    assert_eq!(history[0].rejected, 1);
    assert_eq!(history[1].unique, 1);
    assert_eq!(run(&env.library, &again)["unique"], 1);
}
