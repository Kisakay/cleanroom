//! Safeguards against photo loss and disk overload (audit of 2026-11-30).
mod common;

use std::fs;
use std::io::Write;

use common::*;

fn cleanup() -> Run {
    Run { delete_sources: true, permanent: true, ..Run::default() }
}

/// A reformatted card can hold a new photo with the same name, size and date as an old one that was already
/// imported: the cleanup reads the source again and does not delete it.
#[test]
fn replaced_source_with_same_size_and_date_is_kept() {
    let env = Env::new();
    let photo = env.source.join("IMG_0001.jpg");
    save_jpeg(&scene(41), &photo, 90, None);
    run(&env.library, &env.source);
    let metadata = fs::metadata(&photo).unwrap();
    let mut bytes = fs::read(&photo).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF; // different content, same size
    fs::write(&photo, &bytes).unwrap();
    fs::set_times(&photo, fs::FileTimes::new().set_modified(metadata.modified().unwrap())).unwrap();
    let mut sorter = sorter(&env.library);
    let result = sorter.clean_sources(&env.source, true).unwrap();
    assert_eq!(result["deleted"], 0, "{result:#}");
    assert!(photo.is_file(), "the new photo must never be deleted");
}

/// A skipped member (dangerous path) makes the archive incomplete: it is never deleted.
#[test]
fn archive_with_skipped_member_is_never_deleted() {
    let env = Env::new();
    let archive = env.source.join("album.tar");
    let ok = fs::read({
        let path = env.path().join("ok.jpg");
        save_jpeg(&scene(42), &path, 90, None);
        path
    })
    .unwrap();
    let mut data = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut data);
        for (name, content) in [("album/ok.jpg", ok.clone()), ("album/other.jpg", ok[..ok.len() / 2].to_vec())] {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, content.as_slice()).unwrap();
        }
        builder.finish().unwrap();
    }
    // Replaces the name of the second member with a path that escapes the extraction folder.
    let position = data.windows(15).position(|w| w == b"album/other.jpg").unwrap();
    data[position..position + 15].copy_from_slice(b"../../break.jpg");
    let mut header = tar::Header::from_byte_slice(&data[position..position + 512]).clone();
    header.set_cksum();
    data[position..position + 512].copy_from_slice(header.as_bytes());
    fs::File::create(&archive).unwrap().write_all(&data).unwrap();
    let result = run_with(&env.library, &env.source, Run { delete_zips: true, permanent: true, ..Run::default() });
    assert_eq!(result["unique"], 1, "{result:#}");
    assert!(archive.is_file(), "incomplete archive kept: {result:#}");
    let cleaned = run_with(&env.library, &env.source, cleanup());
    assert!(archive.is_file(), "the cleanup does not delete it either: {cleaned:#}");
}

/// A simulation writes nothing to disk, even for an archive.
#[test]
fn simulation_never_extracts_archives() {
    let env = Env::new();
    let photo = env.path().join("p.jpg");
    save_jpeg(&scene(43), &photo, 90, None);
    plain_zip(&env.source.join("album.zip"), &[("a/p.jpg", fs::read(&photo).unwrap())]);
    let mut sorter = sorter(&env.library);
    let result = sorter.simulate(&env.source).unwrap();
    assert!(files(&env.library.join(".cleanroom/extracted-archives")).is_empty(), "{result:#}");
    let errors = result["errors"].as_array().unwrap();
    assert!(errors.iter().any(|e| e.as_str().unwrap().contains("not simulated")), "{result:#}");
}

/// The automatic verification reads a share of the library again each day: in one cycle everything is read, and
/// a damaged file is reported on the day it is read.
#[test]
fn rolling_verification_covers_everything_in_one_cycle() {
    let env = Env::new();
    for seed in 50..53 {
        save_jpeg(&scene(seed), &env.source.join(format!("p{seed}.jpg")), 90, None);
    }
    run(&env.library, &env.source);
    let mut sorter = sorter(&env.library);
    let mut hashed = 0;
    for _ in 0..3 {
        let result = sorter.verify_rolling(3).unwrap();
        assert_eq!(result["hashed"], 1, "one third per pass: {result:#}");
        hashed += result["hashed"].as_u64().unwrap();
    }
    assert_eq!(hashed, 3);
    let verified: i64 = sorter.db.query_row("SELECT COUNT(DISTINCT path) FROM verifications", [], |r| r.get(0)).unwrap();
    assert_eq!(verified, 3, "each file read once in the cycle");
    // A damaged file is detected when its turn comes (here: read everything in one pass).
    let victim = files(&env.library.join("dedup")).into_iter().find(|f| f.ends_with(".jpg")).unwrap();
    let path = env.library.join("dedup").join(&victim);
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    fs::write(&path, bytes).unwrap();
    let result = sorter.verify_rolling(1).unwrap();
    assert_eq!(result["corrupted"].as_array().unwrap().len(), 1, "{result:#}");
}

/// The gallery reads metadata without decoding the image: same values as the full analysis.
#[test]
fn metadata_without_decoding_matches_full_analysis() {
    use cleanroom::core::media::{image_info, media_metadata};
    let env = Env::new();
    let path = env.path().join("m.jpg");
    save_jpeg(&scene(54), &path, 90, Some(&exif("2021:03:04 05:06:07").model("Pixel 7").gps(45.0, 5.0)));
    let (full, quick) = (image_info(&path), media_metadata(&path));
    assert_eq!((quick.width, quick.height, &quick.taken, &quick.camera), (full.width, full.height, &full.taken, &full.camera));
    assert_eq!((quick.lat, quick.lon, &quick.date), (full.lat, full.lon, &full.date));
    assert!(quick.phash.is_none() && full.phash.is_some(), "no fingerprint computed for the gallery");
}

/// "Empty the device after import": imported and verified media leave the phone, but its folders (DCIM/Camera)
/// stay in place for the camera app.
#[test]
fn device_cleanup_keeps_device_folders() {
    let env = Env::new();
    let dcim = env.dir("phone/DCIM");
    let camera = dcim.join("Camera");
    mkdir(&camera);
    let photo = camera.join("IMG_0002.jpg");
    save_jpeg(&scene(42), &photo, 90, None);
    let mut sorter = cleanroom::core::sorter::PhotoSorter::with_options(&env.library,
        cleanroom::core::sorter::SorterOptions { keep_folders: true, ..Default::default() }).unwrap();
    let result = sorter.process(&dcim, true, true, false, false).unwrap();
    assert_eq!(result["unique"], 1, "{result:#}");
    assert_eq!(result["deleted"], 1, "{result:#}");
    assert!(!photo.exists(), "the imported and verified photo must leave the device");
    assert!(camera.is_dir(), "the camera folder must stay");
    assert_eq!(files(&env.library.join("dedup")).len(), 1);
}
