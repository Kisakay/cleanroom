//! Library tools: verification, reorganisation, backup, archives and merging.

use std::path::Path;
use std::sync::{Arc, Mutex};

use cleanroom_testkit::*;
use cleanroom_core::media::image_info;
use cleanroom_core::sorter::{PasswordProvider, PhotoSorter, SorterOptions};
use serde_json::json;

fn with_provider(library: &Path, provider: PasswordProvider) -> PhotoSorter {
    PhotoSorter::with_options(library, SorterOptions { password_provider: Some(provider), ..SorterOptions::default() })
        .unwrap()
}

#[test]
fn verify_reports_corrupted_missing_and_indexes_new_files() {
    let env = Env::new();
    save_jpeg(&scene(1), &env.source.join("A.jpg"), 90, Some(&exif("2021:03:04 05:06:07")));
    save_jpeg(&scene(2), &env.source.join("B.jpg"), 90, Some(&exif("2021:03:05 05:06:07")));
    run(&env.library, &env.source);
    let dedup = env.library.join("dedup/2021/03");
    write(&dedup.join("A.jpg"), b"damaged");
    std::fs::remove_file(dedup.join("B.jpg")).unwrap();
    save(&scene(3), &env.library.join("dedup/added_by_hand.jpg"));
    let result = sorter(&env.library).verify(true).unwrap();
    assert_eq!(result["corrupted"], json!(["dedup/2021/03/A.jpg"]), "{result:#}");
    assert_eq!(result["missing"], json!(["dedup/2021/03/B.jpg"]), "{result:#}");
    assert_eq!(result["indexed"], 1, "{result:#}");
}

#[test]
fn reorganize_by_day() {
    let env = Env::new();
    save_jpeg(&scene(1), &env.source.join("A.jpg"), 90, Some(&exif("2021:03:04 05:06:07")));
    run(&env.library, &env.source);
    let mut sorter = sorter(&env.library);
    sorter.set_layout("day").unwrap();
    assert_eq!(sorter.reorganize().unwrap()["moved"], 1);
    drop(sorter);
    assert_eq!(files(&env.library.join("dedup")), ["2021/03/04/A.jpg"]);
    assert_eq!(run(&env.library, &env.source)["processed"], 0); // the catalogue follows the move
}

#[test]
fn set_date_moves_and_writes_exif() {
    let env = Env::new();
    save_jpeg(&scene(5), &env.source.join("undated.jpg"), 90, None);
    run(&env.library, &env.source);
    let new = sorter(&env.library).set_date("dedup/unknown-date/undated.jpg", "2019-08-15 18:30", true).unwrap();
    assert_eq!(new, "dedup/2019/08/undated.jpg");
    assert_eq!(image_info(&env.library.join(&new)).taken.as_deref(), Some("2019-08-15 18:30:00"));
    // The original source (without EXIF) is still recognised as identical.
    let again = env.dir("again");
    copy(&env.source.join("undated.jpg"), &again.join("copy.jpg"));
    let result = run(&env.library, &again);
    assert_eq!(result["reasons"], json!({"identical content (byte for byte)": 1}), "{result:#}");
    assert_eq!(files(&env.library.join("duplicates")), ["2019/08/copy.jpg"]);
}

#[test]
fn aes_zip_with_password() {
    let env = Env::new();
    let inner = env.path().join("secret.jpg");
    save_jpeg(&scene(8), &inner, 90, None);
    aes_zip(&env.source.join("private.zip"), "secret.jpg", &std::fs::read(&inner).unwrap(), "kitten");
    let asked: Arc<Mutex<Vec<bool>>> = Arc::default();
    let log = asked.clone();
    let mut sorter = with_provider(&env.library, Arc::new(move |_: &Path, retry: bool| {
        log.lock().unwrap().push(retry);
        Some(if retry { "kitten" } else { "wrong" }.into())
    }));
    let result = sorter.process(&env.source, false, false, false, false).unwrap();
    drop(sorter);
    assert_eq!(*asked.lock().unwrap(), [false, true]);
    assert_eq!(result["unique"], 1, "{result:#}");
    assert_eq!(result["errors"], json!([]), "{result:#}");
}

#[test]
fn gps_is_read() {
    let env = Env::new();
    let path = env.path().join("g.jpg");
    save_jpeg(&scene(1), &path, 75, Some(&exif("2020:01:01 10:00:00").gps(48.8584, 2.2945)));
    let info = image_info(&path);
    assert!((info.lat.unwrap() - 48.8584).abs() < 1e-3 && (info.lon.unwrap() - 2.2945).abs() < 1e-3, "{info:?}");
}

fn album_zip(path: &Path, inner: &Path) {
    plain_zip(path, &[("holidays/photo.jpg", std::fs::read(inner).unwrap())]);
}

fn jpg_under(folder: &Path) -> bool {
    files(folder).iter().any(|f| f.ends_with(".jpg"))
}

#[test]
fn zip_extraction_is_removed_and_never_reimported() {
    let env = Env::new();
    let inner = env.path().join("photo.jpg");
    save_jpeg(&scene(20), &inner, 90, None);
    album_zip(&env.source.join("album.zip"), &inner);
    let first = run(&env.library, &env.source);
    assert_eq!(first["unique"], 1, "{first:#}");
    assert_eq!(first["archives_done"], 1, "{first:#}");
    assert!(!jpg_under(&env.library.join(".cleanroom/extracted-archives")));
    assert!(env.source.join("album.zip").is_file()); // option not requested: ZIP kept
    assert_eq!(run(&env.library, &env.source)["processed"], 0);
    assert!(files(&env.library.join("duplicates")).is_empty());
}

#[test]
fn delete_zips_after_import_but_keeps_incomplete() {
    let env = Env::new();
    let inner = env.path().join("photo.jpg");
    save_jpeg(&scene(21), &inner, 90, None);
    album_zip(&env.source.join("ok.zip"), &inner);
    let other = env.path().join("other.jpg");
    save_jpeg(&scene(22), &other, 90, None);
    encrypted_zip(&env.source.join("locked.zip"), &other);
    let result = run_with(&env.library, &env.source, Run { delete_zips: true, permanent: true, ..Run::default() });
    assert_eq!(result["archives_deleted"], 1, "{result:#}");
    assert_eq!(files(&env.source), ["locked.zip"]);
}

#[test]
fn zip_password_is_remembered() {
    let env = Env::new();
    for (name, seed) in [("one.zip", 30u64), ("two.zip", 31u64)] {
        let inner = env.path().join(format!("{seed}.jpg"));
        save_jpeg(&scene(seed), &inner, 90, None);
        let target = if name == "one.zip" { env.source.join(name) } else { env.path().join(name) };
        aes_zip(&target, &format!("{seed}.jpg"), &std::fs::read(&inner).unwrap(), "kitten");
    }
    let mut sorter = with_provider(&env.library, Arc::new(|_: &Path, _: bool| Some("kitten".into())));
    assert_eq!(sorter.process(&env.source, false, false, false, false).unwrap()["unique"], 1);
    drop(sorter);
    let later = env.dir("later");
    std::fs::rename(env.path().join("two.zip"), later.join("two.zip")).unwrap();
    let mut sorter = cleanroom_testkit::sorter(&env.library); // no provider: nothing to ask
    let result = sorter.process(&later, false, false, false, false).unwrap();
    assert_eq!(result["unique"], 1, "{result:#}");
    assert_eq!(result["errors"], json!([]), "{result:#}");
    assert_eq!(sorter.forget_passwords().unwrap(), 1);
}

#[test]
fn zip_with_other_files_is_never_deleted() {
    let env = Env::new();
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(scene_sized(40, (64, 64)))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let mut exe = b"MZ".to_vec();
    exe.extend([b'x'; 100]);
    plain_zip(&env.source.join("software.zip"), &[("app/icon.png", png), ("app/setup.exe", exe)]);
    let result = run_with(&env.library, &env.source, Run { delete_zips: true, permanent: true, ..Run::default() });
    assert_eq!(result["unique"], 1, "{result:#}");
    assert_eq!(result["archives_done"], 1, "{result:#}");
    assert_eq!(result["archives_deleted"], 0, "{result:#}");
    assert_eq!(files(&env.source), ["software.zip"]);
    sorter(&env.library).clean_sources(&env.source, true).unwrap();
    assert_eq!(files(&env.source), ["software.zip"]);
}
