//! Export (ZIP, HEIC conversion) and the command-line interface.
mod support;

use std::io::Read;
use std::process::Command;

use cleanroom_testkit::*;
use support::*;
use cleanroom::core::catalog::{export_files, ExportOptions};

#[test]
fn export_zip_with_heic_conversion() {
    if !ffmpeg() {
        eprintln!("ffmpeg missing: test skipped");
        return;
    }
    let env = Env::new();
    // No HEVC/HEIF encoder in Rust: ffmpeg produces an AVIF image (same HEIF/ISOBMFF container).
    let png = env.path().join("source.png");
    save(&scene_sized(1, (400, 300)), &png);
    let heic = env.path().join("photo.heic");
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(&png)
        .args(["-c:v", "libaom-av1", "-still-picture", "1", "-pix_fmt", "yuv420p", "-f", "avif"])
        .arg(&heic)
        .status()
        .unwrap();
    assert!(status.success());
    let jpeg = env.path().join("other.jpg");
    save(&scene_sized(2, (400, 300)), &jpeg);
    let target = env.path().join("shared.zip");
    let options = ExportOptions { as_zip: true, convert_heic: true, ..ExportOptions::default() };
    let result = export_files(&[heic, jpeg.clone(), jpeg], &target, &options, None).unwrap();
    assert_eq!(result["exported"], 3, "{result:#}");
    let mut package = zip::ZipArchive::new(std::fs::File::open(&target).unwrap()).unwrap();
    let mut names: Vec<String> = package.file_names().map(str::to_string).collect();
    names.sort();
    assert_eq!(names, ["other (1).jpg", "other.jpg", "photo.jpg"]);
    let mut data = Vec::new();
    package.by_name("photo.jpg").unwrap().read_to_end(&mut data).unwrap();
    assert_eq!(image::guess_format(&data).unwrap(), image::ImageFormat::Jpeg);
    let image = image::load_from_memory(&data).unwrap();
    assert_eq!((image.width(), image.height()), (400, 300));
}

#[test]
fn new_cli_commands() {
    let env = Env::new();
    let (library, source) = (env.library.to_str().unwrap(), env.source.to_str().unwrap());
    let image = scene(1);
    save_jpeg(&image, &env.source.join("A.jpg"), 95, Some(&exif("2021:03:04 05:06:07")));
    save_jpeg(&resize(&image, 800, 600), &env.source.join("A_small.jpg"), 55, None);
    assert_eq!(main(&["simulate", library, source])["dry_run"], true);
    assert!(files(&env.library.join("dedup")).is_empty());
    main(&["import", library, source, "--sensitivity", "exact"]);
    let out = binary(&env, &["dedupe", library]);
    assert!(out.contains("Near-duplicates: 1") && out.contains("set aside"), "{out}");
    assert_eq!(main(&["dedupe", library, "--apply"])["applied_count"], 1);
    assert_eq!(main(&["undo-dedupe", library])["restored"], 1);
    assert_eq!(main(&["storage", library])["folders"]["dedup"]["count"], 2);
    assert_eq!(main(&["compact", library])["linked"], 0);
    assert!(main(&["clean-cache", library]).get("freed_bytes").is_some());
    assert!(main(&["date", library])["suggested"].as_i64().unwrap() >= 1);
    assert_eq!(main(&["stats", library])["total"], 2);
}
