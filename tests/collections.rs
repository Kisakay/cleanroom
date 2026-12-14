//! Collections, albums, favourites and media details.
mod common;

use chrono::{Datelike, Local};
use common::*;
use image::{Rgb, RgbImage};
use cleanroom::core::catalog::{exif_details, export_files, Catalog, ExportOptions, MediaItem, Query};

fn detailed(seed: u64) -> RgbImage {
    let mut image = scene(seed);
    for x in (0..image.width()).step_by(7) {
        // fine textures: a real sharp photo
        for y in (0..image.height()).step_by(5) {
            image.put_pixel(x, y, Rgb([255, 255, 255]));
        }
    }
    image
}

fn names(rows: &[MediaItem]) -> Vec<String> {
    let mut names: Vec<String> = rows.iter().map(|r| r.path.rsplit('/').next().unwrap().to_string()).collect();
    names.sort();
    names
}

#[test]
fn collections_and_sort() {
    let env = Env::new();
    let source = &env.source;
    let today = Local::now();
    let sharp = detailed(1);
    let taken = format!("{}:{:02}:{:02} 10:00:00", today.year() - 3, today.month(), today.day());
    save_jpeg(&sharp, &source.join("sharp.jpg"), 95, Some(&exif(&taken)));
    save_jpeg(&image::imageops::blur(&sharp, 8.0), &source.join("blurry.jpg"), 95, Some(&exif("2020:01:01 10:00:01")));
    capture("Hello", &source.join("Screenshot_20240101-101010.png"));
    save(&RgbImage::from_pixel(40, 40, Rgb([255, 0, 0])), &source.join("small.png"));
    run(&env.library, source);
    let mut catalog = Catalog::open(&env.library).unwrap();
    catalog.refresh(None, None, None).unwrap();
    let q = |query: Query| catalog.query(&query).unwrap();
    assert_eq!(names(&q(Query { blurry: true, ..Query::default() })), ["blurry.jpg"]);
    assert_eq!(names(&q(Query { screenshots: true, ..Query::default() })),
               ["Screenshot_20240101-101010.png", "small.png"]);
    assert_eq!(names(&q(Query { memories: true, ..Query::default() })), ["sharp.jpg"]);
    assert_eq!(q(Query { recent: true, ..Query::default() }).len(), 4);
    let big = q(Query { big: true, ..Query::default() });
    assert!(big[0].size >= big[big.len() - 1].size);
    let newest = q(Query::default()).remove(0);
    let oldest = q(Query { oldest_first: true, ..Query::default() }).remove(0);
    assert!(newest.path.ends_with("Screenshot_20240101-101010.png"), "{}", newest.path);
    assert!(oldest.path.ends_with("blurry.jpg"), "{}", oldest.path);
    let counts = catalog.collection_counts().unwrap();
    assert_eq!((counts.blurry, counts.screenshots, counts.memories, counts.recent), (1, 2, 1, 4), "{counts:?}");
    assert_eq!((counts.small, counts.undated), (1, 1), "{counts:?}"); // the screenshot is dated by its name
    assert_eq!(catalog.refresh(None, None, None).unwrap(), 0);
    let target = env.library.parent().unwrap().join("catalogue.csv");
    assert_eq!(catalog.export_csv(&target).unwrap(), 4);
    let text = std::fs::read_to_string(&target).unwrap();
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let header: Vec<&str> = text.lines().next().unwrap().split(';').collect();
    for column in ["path", "camera", "sharpness"] {
        assert!(header.contains(&column), "{header:?}");
    }
}

#[test]
fn export_resized_without_metadata() {
    let env = Env::new();
    let a = env.source.join("A.jpg");
    save_jpeg(&scene(1), &a, 95, Some(&exif("2021:01:01 10:00:00").gps(48.85, 2.29)));
    let options = ExportOptions { max_side: Some(800), strip_metadata: true, ..ExportOptions::default() };
    let target = env.path().join("shared");
    let result = export_files(&[a.clone(), a.clone()], &target, &options, None).unwrap();
    assert_eq!(result["exported"], 2, "{result:#}");
    let mut exported: Vec<_> = std::fs::read_dir(&target).unwrap().map(|e| e.unwrap().path()).collect();
    exported.sort();
    let names: Vec<String> = exported.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["A (1).jpg", "A.jpg"]);
    let image = image::open(&exported[1]).unwrap();
    assert_eq!(image.width().max(image.height()), 800);
    let bytes = std::fs::read(&exported[1]).unwrap();
    assert!(!bytes.windows(6).any(|w| w == b"Exif\0\0"), "EXIF still present");
}

#[test]
fn exif_details_are_formatted() {
    let env = Env::new();
    let mut data = exif("2021:01:01 10:00:00");
    // Pillow stores 1.8, 0.008 and 4.38 as reduced rationals.
    data.fnumber = Some((9, 5));
    data.exposure = Some((1, 125));
    data.iso = Some(125);
    data.focal = Some((219, 50));
    let path = env.path().join("x.jpg");
    save_jpeg(&scene(1), &path, 75, Some(&data));
    let details = exif_details(&path);
    let get = |key: &str| details.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("");
    assert_eq!(get("Aperture"), "f/1.8", "{details:?}");
    assert_eq!(get("Shutter speed"), "1/125 s", "{details:?}");
    assert_eq!(get("ISO"), "125");
    assert_eq!(get("Focal length"), "4.38 mm");
    assert_eq!(get("Camera"), "Google Pixel 7");
}
