//! One-time upgrade of libraries created by PhotoClair, whose folders, internal files and catalogue values had
//! French names.
//!
//! The upgrade runs before anything else touches a library. Each step can be replayed safely after a crash:
//! 1. the catalogue is backed up, then rewritten in a single transaction that also records a marker;
//! 2. folders and internal files are renamed, never over a folder that already holds data.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

/// Control folder of a library.
pub const CONTROL_DIR: &str = ".cleanroom";
/// Control folder written by PhotoClair.
pub const LEGACY_CONTROL_DIR: &str = ".photoclair";

/// Settings key recording that the catalogue no longer holds legacy values.
const MARKER: &str = "names_version";
const NAMES_VERSION: &str = "2";

/// Library folders: (legacy name, current name).
const LIBRARY_FOLDERS: &[(&str, &str)] = &[("a_traiter", "inbox"), ("doubles", "duplicates")];
/// Files and folders inside the control folder.
const CONTROL_ENTRIES: &[(&str, &str)] = &[
    ("vignettes", "thumbnails"),
    ("archives_extraites", "extracted-archives"),
    ("dernier_import.json", "last-import.json"),
    ("traitement.lock", "processing.lock"),
    ("carte.html", "map.html"),
];
/// Folders created by the layouts, anywhere below dedup and duplicates.
const LAYOUT_FOLDERS: &[(&str, &str)] = &[("date_inconnue", "unknown-date"), ("appareil_inconnu", "unknown-camera")];
/// Match reasons stored in imports.reason and pairs.reason.
const REASONS: &[(&str, &str)] =
    &[("identique", "identical"), ("metadonnees", "metadata"), ("visuel", "visual"), ("rejet", "rejected")];
/// Date sources stored in known.date_source.
const DATE_SOURCES: &[(&str, &str)] = &[
    ("Métadonnées du média", "Media metadata"),
    ("Nom du fichier", "File name"),
    ("Dossier d’origine", "Original folder"),
    ("Date inconnue", "Unknown date"),
    ("Correction manuelle", "Manual correction"),
];
/// Folder layouts stored in settings.layout.
pub const LAYOUTS: &[(&str, &str)] = &[("mois", "month"), ("jour", "day"), ("annee", "year"), ("appareil", "camera")];
/// Suffixes of unfinished copies left by PhotoClair, still removed by the cache cleanup.
pub const LEGACY_PARTIAL_SUFFIXES: &[&str] = &[".copie-partielle", ".partiel"];
/// Values of the user settings file written by PhotoClair: (key, legacy value, current value).
pub const SETTING_VALUES: &[(&str, &str, &str)] = &[
    ("theme", "sombre", "dark"),
    ("theme", "clair", "light"),
    ("sort", "Ancien d’abord", "Oldest first"),
    ("sort", "Récent d’abord", "Newest first"),
    ("thumb_size", "Petites vignettes", "120"),
    ("thumb_size", "Vignettes moyennes", "160"),
    ("thumb_size", "Grandes vignettes", "230"),
];
/// Keys of the user settings file renamed since PhotoClair: (legacy key, current key).
pub const SETTING_KEYS: &[(&str, &str)] = &[("backup_doubles", "backup_duplicates")];

/// Control folder of a library, legacy name included (a library that has not been opened since the rename).
pub fn control_dir_any(library: &Path) -> Option<PathBuf> {
    [CONTROL_DIR, LEGACY_CONTROL_DIR].iter().map(|name| library.join(name)).find(|path| path.is_dir())
}

/// Brings a library created by PhotoClair up to date. Does nothing for a current or brand-new library.
pub fn library(library: &Path) -> Result<()> {
    let legacy = library.join(LEGACY_CONTROL_DIR);
    let current = library.join(CONTROL_DIR);
    let control = if legacy.join("catalogue.sqlite").is_file() && !current.join("catalogue.sqlite").is_file() {
        legacy.clone()
    } else {
        current.clone()
    };
    let catalogue = control.join("catalogue.sqlite");
    if catalogue.is_file() {
        upgrade_catalogue(library, &catalogue)?;
    }
    for (old, new) in CONTROL_ENTRIES {
        move_entry(&control.join(old), &control.join(new))?;
    }
    move_entry(&legacy, &current)?;
    for (old, new) in LIBRARY_FOLDERS {
        move_entry(&library.join(old), &library.join(new))?;
    }
    for root in ["dedup", "duplicates"] {
        rename_layout_folders(&library.join(root), 0)?;
    }
    Ok(())
}

/// Rewrites legacy values in the catalogue once, after a backup copy.
fn upgrade_catalogue(library: &Path, catalogue: &Path) -> Result<()> {
    let db = Connection::open(catalogue).with_context(|| format!("opening {}", catalogue.display()))?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    let has_settings: bool = db
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='settings'", [], |r| r.get(0))
        .map(|n: i64| n > 0)?;
    if !has_settings {
        return Ok(()); // empty catalogue: the schema is created with current values
    }
    let done: Option<String> =
        db.query_row("SELECT value FROM settings WHERE key=?", [MARKER], |r| r.get(0)).ok();
    if done.as_deref() == Some(NAMES_VERSION) {
        return Ok(());
    }
    let backup = catalogue.with_file_name("catalogue-before-rename.sqlite");
    if !backup.exists() {
        db.execute("VACUUM INTO ?", [backup.to_string_lossy().as_ref()]).context("catalogue backup")?;
    }
    let library_prefix = format!("{}{}", library.to_string_lossy(), std::path::MAIN_SEPARATOR);
    let transaction = db.unchecked_transaction()?;
    for (table, column) in text_columns(&db)? {
        let target = format!("\"{table}\" SET \"{column}\"");
        let col = format!("\"{column}\"");
        // Paths relative to the library.
        transaction.execute(
            &format!("UPDATE {target} = 'duplicates/' || substr({col}, 9) WHERE {col} LIKE 'doubles/%'"), [])?;
        transaction.execute(
            &format!("UPDATE {target} = '.cleanroom/extracted-archives/' || substr({col}, 32)
                      WHERE {col} LIKE '.photoclair/archives_extraites/%'"), [])?;
        for (old, new) in LAYOUT_FOLDERS {
            transaction.execute(
                &format!("UPDATE {target} = replace({col}, '/{old}/', '/{new}/')
                          WHERE ({col} LIKE 'dedup/%' OR {col} LIKE 'duplicates/%') AND {col} LIKE '%/{old}/%'"),
                [])?;
        }
        // Absolute paths inside this library.
        for (old, new) in [("a_traiter", "inbox"), ("doubles", "duplicates"),
                           (".photoclair/archives_extraites", ".cleanroom/extracted-archives"),
                           (".photoclair", ".cleanroom")] {
            let from = format!("{library_prefix}{old}{}", std::path::MAIN_SEPARATOR);
            let to = format!("{library_prefix}{new}{}", std::path::MAIN_SEPARATOR);
            transaction.execute(
                &format!("UPDATE {target} = ?2 || substr({col}, length(?1) + 1) WHERE substr({col}, 1, length(?1)) = ?1"),
                params![from, to])?;
        }
        // Content keys: quick video fingerprints and identical copies.
        transaction.execute(
            &format!("UPDATE {target} = 'quick-' || substr({col}, 8) WHERE {col} LIKE 'rapide-%'"), [])?;
        transaction.execute(
            &format!("UPDATE {target} = 'copy:' || substr({col}, 7) WHERE {col} LIKE 'copie:%'"), [])?;
    }
    // Path lists kept as JSON in settings (flat_images…).
    transaction.execute(
        "UPDATE settings SET value = replace(replace(replace(value, '\"doubles/', '\"duplicates/'),
                '/date_inconnue/', '/unknown-date/'), '/appareil_inconnu/', '/unknown-camera/')
         WHERE substr(value, 1, 1) IN ('[', '{')", [])?;
    transaction.execute(
        "UPDATE settings SET key = 'archive_only_media:quick-' || substr(key, 27)
         WHERE key LIKE 'archive_only_media:rapide-%'", [])?;
    for (table, column) in [("imports", "reason"), ("pairs", "reason")] {
        if has_column(&db, table, column)? {
            for (old, new) in REASONS {
                transaction.execute(&format!("UPDATE {table} SET {column}=? WHERE {column}=?"), [new, old])?;
            }
        }
    }
    if has_column(&db, "known", "date_source")? {
        for (old, new) in DATE_SOURCES {
            transaction.execute("UPDATE known SET date_source=? WHERE date_source=?", [new, old])?;
        }
    }
    for (old, new) in LAYOUTS {
        transaction.execute("UPDATE settings SET value=? WHERE key='layout' AND value=?", [new, old])?;
    }
    transaction.execute("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)", [MARKER, NAMES_VERSION])?;
    transaction.commit()?;
    Ok(())
}

fn text_columns(db: &Connection) -> Result<Vec<(String, String)>> {
    let tables: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut columns = Vec::new();
    for table in tables {
        let mut statement = db.prepare(&format!("SELECT name, type FROM pragma_table_info('{table}')"))?;
        let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, kind) = row?;
            if kind.eq_ignore_ascii_case("TEXT") {
                columns.push((table.clone(), name));
            }
        }
    }
    Ok(columns)
}

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let count: i64 = db.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?"), [column], |r| r.get(0))?;
    Ok(count > 0)
}

/// Renames old to new. An empty folder already at new is replaced; one holding data is left alone, so that
/// nothing is ever overwritten (the library keeps working, the legacy folder is simply reported).
fn move_entry(old: &Path, new: &Path) -> Result<()> {
    if !old.exists() {
        return Ok(());
    }
    if new.exists() {
        let empty = new.is_dir() && fs::read_dir(new).map(|mut e| e.next().is_none()).unwrap_or(false);
        if !empty {
            log::warn!("Not renamed, {} already exists: {}", new.display(), old.display());
            return Ok(());
        }
        fs::remove_dir(new)?;
    }
    fs::rename(old, new).with_context(|| format!("renaming {} to {}", old.display(), new.display()))
}

/// unknown-date and unknown-camera sit at most three levels below dedup (camera / year / month).
fn rename_layout_folders(folder: &Path, depth: usize) -> Result<()> {
    if depth > 3 {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(folder) else { return Ok(()) };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    children.sort();
    for child in children {
        let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let target = LAYOUT_FOLDERS.iter().find(|(old, _)| *old == name).map(|(_, new)| folder.join(new));
        let child = match target {
            Some(target) => {
                move_entry(&child, &target)?;
                if target.is_dir() { target } else { child }
            }
            None => child,
        };
        rename_layout_folders(&child, depth + 1)?;
    }
    Ok(())
}
