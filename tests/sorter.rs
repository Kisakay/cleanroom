//! Import and sorting.
mod common;

use common::*;
use cleanroom::core::media::image_info;

#[test]
fn exif_date_original_is_read() {
    let env = Env::new();
    let path = env.path().join("a.jpg");
    save_jpeg(&scene(1), &path, 90, Some(&exif("2023:05:14 10:00:00").subsec("123")));
    let info = image_info(&path);
    assert_eq!(info.taken.as_deref(), Some("2023-05-14 10:00:00"));
    assert_eq!(info.subsec.as_deref(), Some("123"));
    assert_eq!(info.camera.as_deref(), Some("google pixel 7"));
}

fn duplicate_levels(level: &'static str) {
    let env = Env::new();
    let source = &env.source;
    let a = scene(1);
    save_jpeg(&a, &source.join("A_original.jpg"), 95, Some(&exif("2023:05:14 10:00:00").subsec("123")));
    copy(&source.join("A_original.jpg"), &source.join("A_copy.jpg"));
    save_jpeg(&resize(&a, 800, 600), &source.join("A_whatsapp.jpg"), 60, None);
    let b = scene(2);
    save(&b, &source.join("B.png"));
    save(&b, &source.join("B.tiff"));
    save_jpeg(&scene_with(1, (1600, 1200), 60), &source.join("A_burst.jpg"), 95,
              Some(&exif("2023:05:14 10:00:00").subsec("456")));
    save_jpeg(&scene(3), &source.join("C.jpg"), 90, None);
    capture("Hello, how are you?", &source.join("capture_0.png"));
    capture("See you tomorrow at 6pm at Zoë's", &source.join("capture_1.png"));

    let result = run_with(&env.library, source, sensitivity(level));

    assert_eq!(result["unique"], 6, "{result:#}"); // A, burst, B, C, 2 screenshots
    assert_eq!(result["duplicates"], 3, "{result:#}");
    let reasons = &result["reasons"];
    assert_eq!(reasons["identical content (byte for byte)"], 1, "{result:#}");
    assert_eq!(reasons["same pixels (different format or metadata)"], 1, "{result:#}");
    assert_eq!(reasons["visually identical (recompressed or resized)"], 1, "{result:#}");
    assert!(files(&env.library.join("dedup")).contains(&"2023/05/A_burst.jpg".to_string()));
}

#[test]
fn duplicate_levels_normal() {
    duplicate_levels("normal");
}

#[test]
fn duplicate_levels_large() {
    duplicate_levels("large");
}

#[test]
fn exact_mode_only_matches_bytes() {
    let env = Env::new();
    let image = scene(2);
    save(&image, &env.source.join("B.png"));
    save(&image, &env.source.join("B.bmp"));
    let result = run_with(&env.library, &env.source, sensitivity("exact"));
    assert_eq!(result["unique"], 2);
    assert_eq!(result["duplicates"], 0);
}

#[test]
fn flat_images_compared_by_pixels() {
    let env = Env::new();
    let red = image::RgbImage::from_pixel(50, 50, image::Rgb([255, 0, 0]));
    let blue = image::RgbImage::from_pixel(50, 50, image::Rgb([0, 0, 255]));
    save(&red, &env.source.join("x.png"));
    save(&red, &env.source.join("x.bmp"));
    save(&blue, &env.source.join("y.png"));
    let result = run(&env.library, &env.source);
    assert_eq!(result["unique"], 2);
    assert_eq!(result["duplicates"], 1);
}

#[test]
fn better_version_is_promoted() {
    let env = Env::new();
    let src = env.dir("src");
    let image = scene(7);
    save_jpeg(&resize(&image, 640, 480), &src.join("E_small.jpg"), 70, None);
    run(&env.library, &src);
    save_jpeg(&image, &src.join("E_large.jpg"), 95, Some(&exif("2022:01:02 03:04:05")));
    let result = run(&env.library, &src);
    assert_eq!(result["promoted"], 1, "{result:#}");
    assert!(files(&env.library.join("dedup")).contains(&"2022/01/E_large.jpg".to_string()));
    assert!(files(&env.library.join("duplicates")).contains(&"unknown-date/E_small.jpg".to_string()));
}

#[test]
fn rerun_is_idempotent() {
    let env = Env::new();
    save(&scene(3), &env.source.join("C.jpg"));
    run(&env.library, &env.source);
    assert_eq!(run(&env.library, &env.source)["processed"], 0);
}

#[test]
fn encrypted_zip_does_not_abort_import() {
    let env = Env::new();
    let inner = env.path().join("inner.jpg");
    save_jpeg(&scene(9), &inner, 90, None);
    encrypted_zip(&env.source.join("encrypted.zip"), &inner);
    let result = run(&env.library, &env.source);
    assert_eq!(result["unique"], 1, "{result:#}");
    assert!(result["errors"].as_array().unwrap().iter().any(|e| e.as_str().unwrap().contains("password")),
            "{result:#}");
}

#[test]
fn clean_sources_keeps_unimported_and_encrypted() {
    let env = Env::new();
    let source = &env.source;
    let inner = env.path().join("inner.jpg");
    save_jpeg(&scene(9), &inner, 90, None);
    encrypted_zip(&source.join("encrypted.zip"), &inner);
    mkdir(&source.join("sub"));
    save(&scene(11), &source.join("sub/F.jpg"));
    save(&scene(12), &source.join("G.jpg"));
    write(&source.join("G.jpg.supplemental-metadata.json"), r#"{"photoTakenTime": {"timestamp": "1684058400"}}"#);
    let result = run_with(&env.library, source, Run { delete_sources: true, permanent: true, ..Run::default() });
    assert_eq!(result["deleted"], 2, "{result:#}");
    assert_eq!(files(source), ["encrypted.zip"]);
    assert_eq!(files(&env.library.join("dedup")).len(), 4, "{:?}", files(&env.library.join("dedup")));
}

#[test]
fn clear_duplicates_keeps_originals_and_blocks_reimport() {
    let env = Env::new();
    let source = &env.source;
    let image = scene(2);
    save(&image, &source.join("B.png"));
    save(&image, &source.join("B.tiff"));
    copy(&source.join("B.png"), &source.join("B_copy.png"));
    run(&env.library, source);
    let result = sorter(&env.library).clear_duplicates(true).unwrap();
    assert_eq!(result["deleted"], 2, "{result:#}");
    assert_eq!(result["kept"], 0, "{result:#}");
    assert!(files(&env.library.join("duplicates")).is_empty());
    assert_eq!(files(&env.library.join("dedup")).len(), 1);
    assert_eq!(run(&env.library, source)["processed"], 0);
    // Only the identical copy can be deleted from the source: the TIFF version no longer exists anywhere else.
    let cleaned = sorter(&env.library).clean_sources(source, true).unwrap();
    assert_eq!(files(source), ["B.tiff"]);
    assert_eq!(cleaned["deleted"], 2);
}

#[test]
fn hidden_files_and_foreign_duplicates_are_skipped() {
    let env = Env::new();
    let source = &env.source;
    save(&scene(1), &source.join(".trashed-1795979407-IMG.jpg"));
    mkdir(&source.join(".thumbnails"));
    save(&scene(2), &source.join(".thumbnails/t.jpg"));
    let other = source.join("Old library");
    mkdir(&other.join(".cleanroom"));
    mkdir(&other.join("dedup"));
    mkdir(&other.join("duplicates"));
    save(&scene(3), &other.join("dedup/keep.jpg"));
    save(&scene(4), &other.join("duplicates/copy.jpg"));
    save(&scene(7), &source.join("real_photo.jpg"));
    let result = run(&env.library, source);
    assert_eq!(result["scanned"], 1, "{result:#}"); // the other library is skipped entirely
    assert_eq!(files(&env.library.join("dedup")), ["unknown-date/real_photo.jpg"]);
}

#[test]
fn other_library_as_source_skips_its_duplicates() {
    let env = Env::new();
    let other = env.path().join("Database");
    mkdir(&other.join(".cleanroom"));
    mkdir(&other.join("dedup"));
    mkdir(&other.join("duplicates"));
    save(&scene(5), &other.join("dedup/a.jpg"));
    save(&scene(6), &other.join("duplicates/b.jpg"));
    assert_eq!(run(&env.library, &other)["scanned"], 1);
}

#[test]
fn two_libraries_in_one_source_do_not_import_each_other() {
    let env = Env::new();
    let root = env.path().join("Cloud2Local");
    let (first, second) = (root.join("Database"), root.join("Phone/Camera"));
    for (library, seed) in [(&first, 1u64), (&second, 2u64)] {
        mkdir(&library.join("inbox"));
        save(&scene(seed), &library.join(format!("inbox/p{seed}.jpg")));
        run(library, &library.join("inbox"));
        std::fs::remove_dir_all(library.join("inbox")).unwrap(); // p1/p2 now only exist in dedup
    }
    save(&scene(3), &second.join("new.jpg")); // photo synced to the root of the library
    let result = run(&first, &root);
    assert_eq!(result["unique"], 1, "{result:#}"); // only the really new photo
    assert_eq!(files(&first.join("dedup")), ["unknown-date/new.jpg", "unknown-date/p1.jpg"]);
}
