//! Command-line interface.
mod support;

use std::path::Path;

use cleanroom_testkit::*;
use support::*;

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn cli_commands() {
    let env = Env::new();
    let (library, source) = (&env.library, &env.source);
    let image = scene(1);
    save_jpeg(&image, &source.join("A.jpg"), 95, Some(&exif("2021:03:04 05:06:07")));
    save_jpeg(&resize(&image, 800, 600), &source.join("A_small.jpg"), 60, None);
    let out = binary(&env, &[s(library), s(source)]); // legacy syntax
    assert!(out.contains("New items: 1"), "{out}");
    assert!(out.contains("Duplicates: 1"), "{out}");
    assert_eq!(main(&["verify", s(library)])["corrupted"], serde_json::json!([]));
    assert_eq!(main(&["reorganize", s(library), "--layout", "year"])["moved"], 2); // dedup + duplicates
    assert_eq!(files(&library.join("dedup")), ["2021/A.jpg"]);
    assert_eq!(main(&["backup", s(library), s(&env.path().join("backup"))])["copied"], 1);
    assert_eq!(main(&["clear-duplicates", s(library), "--permanent"])["deleted"], 1);
    assert_eq!(main(&["clean-source", s(library), s(source), "--permanent"])["deleted"], 1);
    assert_eq!(files(source), ["A_small.jpg"]); // its only copy was cleared
}
