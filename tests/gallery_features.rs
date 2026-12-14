//! Date search, ratings, tags, captions, bursts, lossless rotation and recompressed videos.
mod common;

use std::path::Path;
use std::process::Command;

use common::*;
use cleanroom::core::catalog::{date_query, Catalog, MediaItem, Query};
use cleanroom::core::media::image_info;
use serde_json::json;

#[test]
fn date_query_parses_english_dates() {
    assert_eq!(date_query("2023").as_deref(), Some("2023"));
    assert_eq!(date_query("2023-5").as_deref(), Some("2023-05"));
    assert_eq!(date_query("05/2023").as_deref(), Some("2023-05"));
    assert_eq!(date_query("May 2023").as_deref(), Some("2023-05"));
    assert_eq!(date_query("14 aug. 2023").as_deref(), Some("2023-08-14"));
    assert_eq!(date_query("14/08/2023").as_deref(), Some("2023-08-14"));
    assert_eq!(date_query("holidays"), None);
    assert_eq!(date_query("2023-13"), None);
}

fn paths(rows: Vec<MediaItem>) -> Vec<String> {
    rows.into_iter().map(|r| r.path).collect()
}

#[test]
fn ratings_tags_captions_search_and_bursts() {
    let env = Env::new();
    for i in 0..3 {
        save_jpeg(&scene(i), &env.source.join(format!("r{i}.jpg")), 75,
                  Some(&exif(&format!("2023:05:14 10:00:0{i}"))));
    }
    save_jpeg(&scene(9), &env.source.join("alone.jpg"), 75, Some(&exif("2023:06:01 10:00:00")));
    run(&env.library, &env.source);
    let mut catalog = Catalog::open(&env.library).unwrap();
    catalog.refresh(None, None, None).unwrap();
    let (a, b) = ("dedup/2023/05/r0.jpg", "dedup/2023/05/r1.jpg");
    catalog.set_rating(&[a], 5).unwrap();
    catalog.set_rating(&[b], 3).unwrap();
    catalog.add_tags(&[a, b], &["Beach, Family"]).unwrap();
    catalog.remove_tags(&[b], &["beach"]).unwrap();
    catalog.set_caption(a, "Sunset in Biarritz with Zoë").unwrap();
    let q = |query: Query| catalog.query(&query).unwrap();
    assert_eq!(paths(q(Query { min_rating: 4, ..Query::default() })), [a]);
    assert_eq!(paths(q(Query { tag: Some("beach".into()), ..Query::default() })), [a]);
    assert_eq!(catalog.all_tags().unwrap(), [("family".to_string(), 2), ("beach".to_string(), 1)]);
    assert_eq!(paths(q(Query { text: "biarritz".into(), ..Query::default() })), [a]);
    assert_eq!(q(Query { text: "may 2023".into(), ..Query::default() }).len(), 3);
    assert_eq!(q(Query { text: "2023-06".into(), ..Query::default() }).len(), 1);
    let mut bursts = paths(q(Query { bursts: true, ..Query::default() }));
    bursts.sort();
    assert_eq!(bursts, [a, b, "dedup/2023/05/r2.jpg"]);
    let stats = catalog.statistics().unwrap();
    assert_eq!((stats.total, stats.rated), (4, 2));
    assert_eq!(stats.by_year, [("2023".to_string(), 4)]);
    assert_eq!(stats.busiest_days[0], ("2023-05-14".to_string(), 3));
}

#[test]
fn lossless_rotation_and_rename() {
    let env = Env::new();
    save_jpeg(&scene_sized(1, (400, 300)), &env.source.join("IMG_1.jpg"), 90, Some(&exif("2022:02:03 04:05:06")));
    run(&env.library, &env.source);
    let relative = "dedup/2022/02/IMG_1.jpg";
    let before = std::fs::read(env.library.join(relative)).unwrap();
    let mut sorter = sorter(&env.library);
    sorter.rotate(relative, true).unwrap();
    let info = image_info(&env.library.join(relative));
    assert_eq!((info.width, info.height), (300, 400));
    let after = std::fs::read(env.library.join(relative)).unwrap();
    assert_eq!(before[before.len() - 2000..], after[after.len() - 2000..]); // image data unchanged
    let result = sorter.rename_by_date(&[relative.to_string()]).unwrap();
    assert_eq!(result["renamed"], json!({relative: "dedup/2022/02/2022-02-03_04-05-06.jpg"}), "{result:#}");
    drop(sorter);
    let again = env.dir("again");
    copy(&env.source.join("IMG_1.jpg"), &again.join("copy.jpg"));
    assert_eq!(run(&env.library, &again)["reasons"], json!({"identical content (byte for byte)": 1}));
}

fn encode(folder: &Path, name: &str, pattern: &str, bitrate: &str, size: &str) {
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "lavfi", "-i", &format!("{pattern}=size={size}:rate=10"), "-t", "4",
               "-b:v", bitrate, "-pix_fmt", "yuv420p"])
        .arg(folder.join(name))
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn recompressed_video_is_recognised() {
    if !ffmpeg() {
        eprintln!("ffmpeg missing: test skipped");
        return;
    }
    let env = Env::new();
    encode(&env.source, "film.mp4", "testsrc", "800k", "320x240");
    encode(&env.source, "film_whatsapp.mp4", "testsrc", "80k", "160x120");
    encode(&env.source, "other.mp4", "mandelbrot", "400k", "320x240");
    let result = run(&env.library, &env.source);
    assert_eq!(result["unique"], 2, "{result:#}");
    assert_eq!(result["duplicates"], 1, "{result:#}");
    assert_eq!(result["reasons"], json!({"visually identical (recompressed or resized)": 1}));
}
