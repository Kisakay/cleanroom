//! Near-duplicate review.
mod common;

use common::*;
use serde_json::json;

/// Library imported in strict mode: the near-duplicates stayed in dedup.
fn library_with_old_duplicates(env: &Env) {
    let image = scene(4);
    save_jpeg(&image, &env.source.join("P_original.jpg"), 95, Some(&exif("2024:07:01 12:00:00").subsec("10")));
    save_jpeg(&resize(&image, 800, 600), &env.source.join("P_whatsapp.jpg"), 55, None);
    save_jpeg(&scene(5), &env.source.join("Q.jpg"), 90, None);
    run_with(&env.library, &env.source, sensitivity("exact"));
    assert_eq!(files(&env.library.join("dedup")).len(), 3);
}

#[test]
fn scan_finds_existing_near_duplicates_without_moving() {
    let env = Env::new();
    library_with_old_duplicates(&env);
    let mut sorter = sorter(&env.library);
    assert_eq!(sorter.scan_library().unwrap()["found"], 1);
    let pairs = sorter.pending_pairs().unwrap();
    assert_eq!(pairs.len(), 1);
    assert!(pairs[0].keep_path.ends_with("P_original.jpg"), "{}", pairs[0].keep_path);
    assert!(pairs[0].other_path.ends_with("P_whatsapp.jpg"), "{}", pairs[0].other_path);
    assert_eq!(pairs[0].keep_dims, (1600, 1200));
    assert_eq!(sorter.scan_library().unwrap()["found"], 0); // no duplicate pair
    drop(sorter);
    assert_eq!(files(&env.library.join("dedup")).len(), 3);
}

#[test]
fn confirm_moves_other_to_duplicates() {
    let env = Env::new();
    library_with_old_duplicates(&env);
    let mut sorter = sorter(&env.library);
    sorter.scan_library().unwrap();
    let pair = sorter.pending_pairs().unwrap().remove(0);
    sorter.resolve_pair(pair.id, "confirm").unwrap();
    assert!(sorter.pending_pairs().unwrap().is_empty());
    drop(sorter);
    assert!(files(&env.library.join("duplicates")).contains(&"2024/07/P_whatsapp.jpg".to_string()));
    assert_eq!(run(&env.library, &env.source)["processed"], 0);
}

#[test]
fn swap_keeps_the_other_file() {
    let env = Env::new();
    library_with_old_duplicates(&env);
    let mut sorter = sorter(&env.library);
    sorter.scan_library().unwrap();
    let id = sorter.pending_pairs().unwrap()[0].id;
    let result = sorter.resolve_pair(id, "swap").unwrap();
    drop(sorter);
    let keep = result["keep"].as_str().unwrap();
    assert!(keep.starts_with("dedup/") && keep.ends_with("P_whatsapp.jpg"), "{result:#}");
    assert!(files(&env.library.join("duplicates")).iter().any(|n| n.ends_with("P_original.jpg")));
}

#[test]
fn keep_both_is_remembered() {
    let env = Env::new();
    let image = scene(4);
    save_jpeg(&image, &env.source.join("P_original.jpg"), 95, None);
    save_jpeg(&resize(&image, 800, 600), &env.source.join("P_whatsapp.jpg"), 55, None);
    run(&env.library, &env.source); // normal import: the copy goes to duplicates
    let mut sorter = sorter(&env.library);
    let pairs = sorter.pending_pairs().unwrap();
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].status, "auto");
    sorter.resolve_pair(pairs[0].id, "both").unwrap();
    drop(sorter);
    assert_eq!(files(&env.library.join("dedup")).len(), 2);
    assert!(files(&env.library.join("duplicates")).is_empty());
    // A new identical copy of the WhatsApp version is no longer mistaken for the original.
    let other = env.dir("again");
    save_jpeg(&resize(&image, 800, 600), &other.join("P_again.jpg"), 55, None);
    let result = run(&env.library, &other);
    assert_eq!(result["reasons"], json!({"identical content (byte for byte)": 1}), "{result:#}");
}
