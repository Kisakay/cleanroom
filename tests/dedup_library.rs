//! Deduplication of an existing library: analysis, review and undo.
mod common;

use std::collections::HashSet;
use std::path::PathBuf;

use common::*;

/// "Old version" library: strict import, then manual filing and leftover duplicates.
fn old_library(env: &Env) -> PathBuf {
    let source = &env.source;
    save_jpeg(&scene(1), &source.join("undated.jpg"), 92, None);
    let image = scene(2);
    save_jpeg(&image, &source.join("holidays.jpg"), 95, None);
    save_jpeg(&resize(&image, 800, 600), &source.join("holidays_whatsapp.jpg"), 55, None);
    run_with(&env.library, source, sensitivity("exact"));
    let dedup = env.library.join("dedup");
    // The user files the undated photo herself...
    mkdir(&dedup.join("2019/06"));
    std::fs::rename(dedup.join("unknown-date/undated.jpg"), dedup.join("2019/06/undated.jpg")).unwrap();
    // ... and the old version had left an identical copy in dedup.
    copy(&dedup.join("2019/06/undated.jpg"), &dedup.join("unknown-date/undated (1).jpg"));
    dedup
}

#[test]
fn analysis_moves_nothing_and_tracks_manual_moves() {
    let env = Env::new();
    let dedup = old_library(&env);
    let before = files(&dedup);
    let result = sorter(&env.library).dedup_library(false).unwrap();
    assert_eq!(result["moved_detected"], 1, "{result:#}");
    assert_eq!(result["missing"], serde_json::json!([]), "{result:#}");
    assert_eq!(result["identical"], 1, "{result:#}");
    assert_eq!(result["similar"], 1, "{result:#}");
    assert!(!result["applied"].as_bool().unwrap_or(false), "{result:#}");
    assert_eq!(files(&dedup), before);
    let keeps: HashSet<&str> =
        result["pairs"].as_array().unwrap().iter().map(|p| p["keep"].as_str().unwrap()).collect();
    assert!(keeps.contains("dedup/2019/06/undated.jpg"), "{keeps:?}"); // the copy filed by hand is kept
}

#[test]
fn apply_respects_manual_placement() {
    let env = Env::new();
    let dedup = old_library(&env);
    let mut sorter = sorter(&env.library);
    let result = sorter.dedup_library(true).unwrap();
    let again = sorter.dedup_library(false).unwrap();
    drop(sorter);
    assert_eq!(result["applied_count"], 2, "{result:#}");
    assert_eq!(files(&dedup), ["2019/06/undated.jpg", "unknown-date/holidays.jpg"]);
    assert_eq!(files(&env.library.join("duplicates")),
               ["2019/06/undated (1).jpg", "unknown-date/holidays_whatsapp.jpg"]);
    assert_eq!(again["identical"], 0);
    assert_eq!(again["similar"], 0);
    assert_eq!(run(&env.library, &env.source)["processed"], 0); // the sources are still recognised
}

#[test]
fn kept_version_takes_place_of_manually_sorted_copy() {
    let env = Env::new();
    let image = scene(3);
    save_jpeg(&image, &env.source.join("large.jpg"), 95, None);
    run_with(&env.library, &env.source, sensitivity("exact"));
    let dedup = env.library.join("dedup");
    // Small copy filed by hand in a dated folder; the large one stayed "undated".
    mkdir(&dedup.join("2018/05"));
    save_jpeg(&resize(&image, 800, 600), &dedup.join("2018/05/small.jpg"), 55, None);
    sorter(&env.library).dedup_library(true).unwrap();
    assert_eq!(files(&dedup), ["2018/05/large.jpg"]);
}
