//! Tar archives (.tgz, .tar.gz, .tar) such as Google Takeout exports, and full cleanup of the sources.
mod common;

use std::fs;
use std::io::Write;
use std::path::Path;

use common::*;

/// Writes a tar archive (gzip-compressed if `gzip`) with the given members.
fn tar_archive(path: &Path, members: &[(&str, Vec<u8>)], gzip: bool) {
    let file = fs::File::create(path).unwrap();
    let writer: Box<dyn Write> = if gzip {
        Box::new(flate2::write::GzEncoder::new(file, flate2::Compression::fast()))
    } else {
        Box::new(file)
    };
    let mut builder = tar::Builder::new(writer);
    for (name, data) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, data.as_slice()).unwrap();
    }
    builder.into_inner().unwrap().flush().unwrap();
}

fn photo(env: &Env, seed: u64) -> Vec<u8> {
    let path = env.path().join(format!("p{seed}.jpg"));
    save_jpeg(&scene(seed), &path, 90, None);
    fs::read(path).unwrap()
}

fn permanent() -> Run {
    Run { delete_sources: true, permanent: true, ..Run::default() }
}

#[test]
fn takeout_tgz_is_imported_and_deleted_once_complete() {
    let env = Env::new();
    let sidecar = br#"{"photoTakenTime": {"timestamp": "1592000000"}}"#.to_vec();
    tar_archive(&env.source.join("takeout-20260110T172652Z-001.tgz"), &[
        ("Takeout/Google Photos/Zoë's birthday/IMG_1.jpg", photo(&env, 31)),
        ("Takeout/Google Photos/Zoë's birthday/IMG_1.jpg.supplemental-metadata.json", sidecar),
        ("Takeout/Google Photos/Zoë's birthday/metadata.json", b"{}".to_vec()),
    ], true);
    let options = Run { delete_zips: true, permanent: true, ..Run::default() };
    let first = run_with(&env.library, &env.source, options);
    assert_eq!(first["unique"], 1, "{first:#}");
    assert_eq!(first["archives_done"], 1, "{first:#}");
    assert_eq!(first["archives_deleted"], 1, "{first:#}");
    assert!(files(&env.library.join("dedup")).iter().any(|f| f.starts_with("2020/06/")), "Google date read");
    assert!(!env.source.join("takeout-20260110T172652Z-001.tgz").exists());
    assert!(files(&env.library.join(".cleanroom/extracted-archives")).is_empty());
}

#[test]
fn tar_with_other_files_is_kept_and_not_reread() {
    let env = Env::new();
    let archive = env.source.join("export.tar.gz");
    tar_archive(&archive, &[("photos/a.jpg", photo(&env, 32)), ("docs/invoice.pdf", b"%PDF".to_vec())], true);
    let first = run_with(&env.library, &env.source, Run { delete_zips: true, permanent: true, ..Run::default() });
    assert_eq!(first["unique"], 1, "{first:#}");
    assert_eq!(first["archives_deleted"], 0, "{first:#}");
    assert!(archive.is_file(), "an archive holding anything other than media is always kept");
    let second = run(&env.library, &env.source);
    assert_eq!(second["processed"], 0, "{second:#}");
}

#[test]
fn plain_tar_and_unsafe_members() {
    let env = Env::new();
    let mut builder = tar::Builder::new(fs::File::create(env.source.join("a.tar")).unwrap());
    let data = photo(&env, 33);
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "ok/b.jpg", data.as_slice()).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_cksum();
    builder.append_link(&mut link, "link.jpg", "/etc/passwd").unwrap();
    builder.finish().unwrap();
    drop(builder);
    let result = run(&env.library, &env.source);
    assert_eq!(result["unique"], 1, "{result:#}");
    let errors = result["errors"].as_array().unwrap();
    assert!(errors.iter().any(|e| e.as_str().unwrap().contains("unsafe path")), "{result:#}");
}

#[test]
fn cleanup_removes_album_json_left_alone() {
    let env = Env::new();
    let album = env.source.join("Takeout/Google Photos/Wedding");
    mkdir(&album);
    save_jpeg(&scene(34), &album.join("IMG_2.jpg"), 90, None);
    write(&album.join("IMG_2.jpg.supplemental-metadata.json"), r#"{"title": "IMG_2.jpg", "photoTakenTime": {"timestamp": "1592000000"}}"#);
    write(&album.join("metadata.json"), r#"{"title": "Wedding", "date": {"timestamp": "1592000000"}, "access": "protected"}"#);
    let keep = env.source.join("notes");
    mkdir(&keep);
    write(&keep.join("config.json"), "{}"); // folder without media: never touched
    let project = env.source.join("project");
    mkdir(&project);
    save_jpeg(&scene(36), &project.join("cover.jpg"), 90, None);
    write(&project.join("settings.json"), r#"{"version": 1}"#); // personal JSON: never deleted
    let result = run_with(&env.library, &env.source, permanent());
    assert_eq!(result["unique"], 2, "{result:#}");
    assert!(!env.source.join("Takeout").exists(), "{:?}", files(&env.source));
    assert!(keep.join("config.json").is_file());
    assert!(project.join("settings.json").is_file(), "{:?}", files(&env.source));
}

#[test]
fn automatic_import_leaves_large_archives_for_later() {
    use cleanroom::core::sorter::{PhotoSorter, SorterOptions};
    let env = Env::new();
    let archive = env.source.join("takeout-big.tgz");
    tar_archive(&archive, &[("Takeout/IMG_9.jpg", photo(&env, 35))], true);
    let options = SorterOptions { max_archive_bytes: Some(10), ..SorterOptions::default() };
    let mut sorter = PhotoSorter::with_options(&env.library, options).unwrap();
    let result = sorter.process(&env.source, false, false, true, false).unwrap();
    assert_eq!(result["unique"], 0, "{result:#}");
    assert!(archive.is_file());
    assert!(files(&env.library.join(".cleanroom/extracted-archives")).is_empty(), "nothing is extracted");
    let errors = result["errors"].as_array().unwrap();
    assert!(errors.iter().any(|e| e.as_str().unwrap().contains("not read by the automatic import")), "{result:#}");
    drop(sorter);
    // An import started by hand reads it normally.
    assert_eq!(run(&env.library, &env.source)["unique"], 1);
}

#[test]
fn bulk_io_is_rate_limited() {
    use cleanroom::core::util::{io_limit_bytes, throttle};
    let limit = io_limit_bytes();
    assert!(limit > 0, "limit active by default");
    let started = std::time::Instant::now();
    // Two seconds of throughput: at least ~1.5 s of waiting (at most half a second of credit at the start).
    for _ in 0..20 {
        throttle((limit / 10) as usize);
    }
    assert!(started.elapsed().as_secs_f64() >= 1.4, "{:?}", started.elapsed());
}
