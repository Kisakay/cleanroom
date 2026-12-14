//! Libraries created by PhotoClair (French folder names and catalogue values) are upgraded on first open.
mod common;

use std::fs;

use cleanroom::core::sorter::PhotoSorter;
use common::*;
use rusqlite::Connection;

/// Turns a current library back into the layout PhotoClair wrote.
fn downgrade(library: &std::path::Path) {
    let db = Connection::open(library.join(".cleanroom/catalogue.sqlite")).unwrap();
    let prefix = format!("{}/", library.display());
    db.execute_batch(&format!(
        "UPDATE known SET canonical = replace(canonical, '/unknown-date/', '/date_inconnue/');
         UPDATE imports SET destination = 'duplicates/' || substr(destination, 12) WHERE destination LIKE 'duplicates/%';
         UPDATE imports SET destination = replace(destination, '/unknown-date/', '/date_inconnue/');
         UPDATE imports SET source = '{prefix}a_traiter/' || substr(source, {start}) WHERE source LIKE '{prefix}inbox/%';
         UPDATE imports SET reason = 'identique' WHERE reason = 'identical';
         UPDATE known SET date_source = 'Date inconnue' WHERE date_source = 'Unknown date';
         DELETE FROM settings WHERE key = 'names_version';",
        start = prefix.len() + "inbox/".len() + 1,
    )).unwrap();
    drop(db);
    for (new, old) in [(".cleanroom/thumbnails", ".cleanroom/vignettes"), ("dedup/unknown-date", "dedup/date_inconnue"),
                       ("duplicates", "doubles"), ("inbox", "a_traiter"), (".cleanroom", ".photoclair")] {
        if library.join(new).exists() {
            fs::rename(library.join(new), library.join(old)).unwrap();
        }
    }
}

#[test]
fn photoclair_library_is_upgraded_on_open() {
    let env = Env::new();
    save_jpeg(&scene(1), &env.source.join("dated.jpg"), 90, Some(&exif("2024:07:14 10:00:00")));
    save_jpeg(&scene(2), &env.source.join("undated.jpg"), 90, None);
    fs::copy(env.source.join("dated.jpg"), env.source.join("dated copy.jpg")).unwrap();
    let first = run(&env.library, &env.source);
    assert_eq!(first["unique"], 2, "{first:#}");
    assert_eq!(first["duplicates"], 1, "{first:#}");
    downgrade(&env.library);
    assert!(env.library.join(".photoclair").is_dir() && env.library.join("doubles").is_dir());

    drop(PhotoSorter::open(&env.library).unwrap());

    for gone in [".photoclair", "doubles", "a_traiter", "dedup/date_inconnue"] {
        assert!(!env.library.join(gone).exists(), "{gone} should be renamed");
    }
    for present in [".cleanroom/catalogue.sqlite", ".cleanroom/catalogue-before-rename.sqlite", "duplicates", "inbox",
                    "dedup/unknown-date"] {
        assert!(env.library.join(present).exists(), "{present} should exist");
    }
    let db = Connection::open(env.library.join(".cleanroom/catalogue.sqlite")).unwrap();
    let paths: Vec<String> = db.prepare("SELECT canonical FROM known UNION SELECT destination FROM imports
                                         WHERE status='copied' AND destination <> ''").unwrap()
        .query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert!(!paths.is_empty());
    for path in &paths {
        assert!(env.library.join(path).is_file(), "catalogue path not found after upgrade: {path}");
    }
    let legacy: i64 = db.query_row(
        "SELECT (SELECT COUNT(*) FROM imports WHERE reason='identique' OR source LIKE '%/a_traiter/%')
              + (SELECT COUNT(*) FROM known WHERE date_source='Date inconnue')", [], |r| r.get(0)).unwrap();
    assert_eq!(legacy, 0, "legacy values left in the catalogue");
    drop(db);

    // Opening again changes nothing, and the library is consistent.
    let mut sorter = PhotoSorter::open(&env.library).unwrap();
    let check = sorter.verify(false).unwrap();
    assert_eq!(check["missing"].as_array().map_or(0, Vec::len), 0, "{check:#}");
    assert_eq!(check["corrupted"].as_array().map_or(0, Vec::len), 0, "{check:#}");
}

/// A folder that already holds data under the new name is never overwritten.
#[test]
fn upgrade_never_overwrites_a_populated_folder() {
    let env = Env::new();
    drop(PhotoSorter::open(&env.library).unwrap());
    fs::create_dir_all(env.library.join("doubles")).unwrap();
    write(&env.library.join("doubles/old.jpg"), b"old");
    write(&env.library.join("duplicates/new.jpg"), b"new");
    drop(PhotoSorter::open(&env.library).unwrap());
    assert!(env.library.join("doubles/old.jpg").is_file());
    assert!(env.library.join("duplicates/new.jpg").is_file());
}
