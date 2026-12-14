//! Versioned catalogue schema.
//!
//! The version is SQLite's `user_version`. Version 1 is the schema of Cleanroom 3.0. Catalogues written before
//! versioning existed (version 0) are brought to version 1 by `baseline`, which only adds what is missing and can
//! run any number of times. Every later change is a numbered migration, applied once, in its own transaction.

use std::collections::HashSet;

use anyhow::{anyhow, Result};
use rusqlite::Connection;

/// Schema version written by this build.
pub const SCHEMA_VERSION: i64 = 1;

/// Migrations after version 1: (version reached, SQL). Append only; never edit a released entry.
const MIGRATIONS: &[(i64, &str)] = &[];

/// Brings a catalogue to SCHEMA_VERSION. Refuses a catalogue written by a newer Cleanroom.
pub fn upgrade(db: &Connection) -> Result<()> {
    let version = version(db)?;
    if version > SCHEMA_VERSION {
        return Err(anyhow!(
            "This library was opened by a newer version of Cleanroom (catalogue schema {version}, this build knows \
             {SCHEMA_VERSION}). Update Cleanroom to open it."
        ));
    }
    if version < 1 {
        let transaction = db.unchecked_transaction()?;
        baseline(&transaction)?;
        transaction.pragma_update(None, "user_version", 1)?;
        transaction.commit()?;
    }
    for (target, sql) in MIGRATIONS {
        if *target > self::version(db)? {
            let transaction = db.unchecked_transaction()?;
            transaction.execute_batch(sql)?;
            transaction.pragma_update(None, "user_version", target)?;
            transaction.commit()?;
        }
    }
    Ok(())
}

/// Schema version of a catalogue (0 before versioning).
pub fn version(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn columns(db: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut statement = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement.query_map([], |row| row.get::<_, String>(1))?.collect::<rusqlite::Result<_>>()?;
    Ok(names)
}

/// Version 1: the Cleanroom 3.0 schema, reached from any earlier catalogue by adding what is missing.
fn baseline(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS known (
            sha TEXT PRIMARY KEY, size INTEGER NOT NULL,
            canonical TEXT NOT NULL, capture_date TEXT, date_source TEXT
        );
        CREATE TABLE IF NOT EXISTS imports (
            id INTEGER PRIMARY KEY, source TEXT NOT NULL,
            size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
            sha TEXT NOT NULL, destination TEXT NOT NULL,
            status TEXT NOT NULL, imported_at TEXT,
            UNIQUE(source, size, mtime_ns)
        );
        CREATE TABLE IF NOT EXISTS archives (
            source TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER,
            sha TEXT, extraction TEXT
        );
        CREATE TABLE IF NOT EXISTS fingerprints (
            sha TEXT PRIMARY KEY, algo INTEGER NOT NULL, kind TEXT,
            width INTEGER, height INTEGER, phash INTEGER, dhash INTEGER,
            detail REAL, taken TEXT, subsec TEXT, camera TEXT,
            duration REAL, pixel TEXT
        );",
    )?;
    if !columns(db, "known")?.contains("master") {
        // master = 1: this content is the reference copy filed in dedup.
        db.execute("ALTER TABLE known ADD COLUMN master INTEGER NOT NULL DEFAULT 1", [])?;
    }
    if !columns(db, "imports")?.contains("reason") {
        db.execute("ALTER TABLE imports ADD COLUMN reason TEXT", [])?;
    }
    let pairs = columns(db, "pairs")?;
    for name in ["from_keep", "from_other", "batch"] {
        if !pairs.is_empty() && !pairs.contains(name) {
            db.execute(&format!("ALTER TABLE pairs ADD COLUMN {name} TEXT"), [])?;
        }
    }
    db.execute("CREATE INDEX IF NOT EXISTS known_canonical ON known(canonical)", [])?;
    db.execute("CREATE INDEX IF NOT EXISTS imports_destination ON imports(destination)", [])?;
    let media = columns(db, "media")?;
    if !media.is_empty() {
        for (name, kind) in [("sharpness", "REAL"), ("screenshot", "INTEGER"), ("added", "TEXT"),
                             ("rating", "INTEGER"), ("tags", "TEXT"), ("caption", "TEXT")] {
            if !media.contains(name) {
                db.execute(&format!("ALTER TABLE media ADD COLUMN {name} {kind}"), [])?;
            }
        }
    }
    let archives = columns(db, "archives")?;
    // incomplete: some files could not be extracted; declined: password refused or not given for this
    // version of the archive (we no longer ask for it); imported: every media file is verified in the
    // library, the extraction is deleted.
    for name in ["incomplete", "declined", "imported"] {
        if !archives.contains(name) {
            db.execute(&format!("ALTER TABLE archives ADD COLUMN {name} INTEGER NOT NULL DEFAULT 0"), [])?;
        }
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS zip_passwords (password TEXT PRIMARY KEY, added TEXT);
        CREATE TABLE IF NOT EXISTS rejected (sha TEXT PRIMARY KEY, name TEXT, added TEXT);
        CREATE TABLE IF NOT EXISTS import_runs (
            id INTEGER PRIMARY KEY, started TEXT, finished TEXT, source TEXT,
            unique_count INTEGER, duplicates INTEGER, rejected INTEGER, bytes INTEGER,
            saved_bytes INTEGER, errors INTEGER
        );
        CREATE TABLE IF NOT EXISTS media (
            path TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER, kind TEXT,
            date TEXT, taken TEXT, camera TEXT, lat REAL, lon REAL,
            width INTEGER, height INTEGER, favorite INTEGER NOT NULL DEFAULT 0,
            sharpness REAL, screenshot INTEGER, added TEXT, rating INTEGER, tags TEXT, caption TEXT
        );
        CREATE INDEX IF NOT EXISTS media_date ON media(date);
        CREATE TABLE IF NOT EXISTS albums (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL);
        CREATE TABLE IF NOT EXISTS album_items (
            album_id INTEGER NOT NULL, path TEXT NOT NULL, PRIMARY KEY(album_id, path)
        );
        CREATE TABLE IF NOT EXISTS pairs (
            id INTEGER PRIMARY KEY, keep_sha TEXT NOT NULL, keep_path TEXT NOT NULL,
            other_sha TEXT NOT NULL, other_path TEXT NOT NULL, reason TEXT NOT NULL,
            status TEXT NOT NULL, created TEXT, from_keep TEXT, from_other TEXT, batch TEXT,
            UNIQUE(keep_sha, other_sha)
        );
        CREATE TABLE IF NOT EXISTS exclusions (
            sha_a TEXT NOT NULL, sha_b TEXT NOT NULL, PRIMARY KEY(sha_a, sha_b)
        );
        CREATE TABLE IF NOT EXISTS verifications (path TEXT PRIMARY KEY, verified_at TEXT NOT NULL);",
    )?;
    Ok(())
}
