-- Cleanroom 3.0 catalogue (schema version 1).
-- Existing SQLite catalogues already hold these tables: every statement is IF NOT EXISTS, so this migration only
-- records the starting point. Catalogues older than version 1 are upgraded by the engine before the store opens them.

CREATE TABLE IF NOT EXISTS known (
    sha TEXT PRIMARY KEY, size INTEGER NOT NULL, canonical TEXT NOT NULL, capture_date TEXT, date_source TEXT,
    master INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS known_canonical ON known(canonical);
CREATE TABLE IF NOT EXISTS imports (
    id INTEGER PRIMARY KEY, source TEXT NOT NULL, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
    sha TEXT NOT NULL, destination TEXT NOT NULL, status TEXT NOT NULL, imported_at TEXT, reason TEXT,
    UNIQUE(source, size, mtime_ns)
);
CREATE INDEX IF NOT EXISTS imports_destination ON imports(destination);
CREATE TABLE IF NOT EXISTS archives (
    source TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER, sha TEXT, extraction TEXT,
    incomplete INTEGER NOT NULL DEFAULT 0, declined INTEGER NOT NULL DEFAULT 0, imported INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS fingerprints (
    sha TEXT PRIMARY KEY, algo INTEGER NOT NULL, kind TEXT, width INTEGER, height INTEGER, phash INTEGER,
    dhash INTEGER, detail REAL, taken TEXT, subsec TEXT, camera TEXT, duration REAL, pixel TEXT
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS zip_passwords (password TEXT PRIMARY KEY, added TEXT);
CREATE TABLE IF NOT EXISTS rejected (sha TEXT PRIMARY KEY, name TEXT, added TEXT);
CREATE TABLE IF NOT EXISTS import_runs (
    id INTEGER PRIMARY KEY, started TEXT, finished TEXT, source TEXT, unique_count INTEGER, duplicates INTEGER,
    rejected INTEGER, bytes INTEGER, saved_bytes INTEGER, errors INTEGER
);
CREATE TABLE IF NOT EXISTS media (
    path TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER, kind TEXT, date TEXT, taken TEXT, camera TEXT,
    lat REAL, lon REAL, width INTEGER, height INTEGER, favorite INTEGER NOT NULL DEFAULT 0, sharpness REAL,
    screenshot INTEGER, added TEXT, rating INTEGER, tags TEXT, caption TEXT
);
CREATE INDEX IF NOT EXISTS media_date ON media(date);
CREATE TABLE IF NOT EXISTS albums (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL);
CREATE TABLE IF NOT EXISTS album_items (album_id INTEGER NOT NULL, path TEXT NOT NULL, PRIMARY KEY(album_id, path));
CREATE TABLE IF NOT EXISTS pairs (
    id INTEGER PRIMARY KEY, keep_sha TEXT NOT NULL, keep_path TEXT NOT NULL, other_sha TEXT NOT NULL,
    other_path TEXT NOT NULL, reason TEXT NOT NULL, status TEXT NOT NULL, created TEXT, from_keep TEXT,
    from_other TEXT, batch TEXT, UNIQUE(keep_sha, other_sha)
);
CREATE TABLE IF NOT EXISTS exclusions (sha_a TEXT NOT NULL, sha_b TEXT NOT NULL, PRIMARY KEY(sha_a, sha_b));
CREATE TABLE IF NOT EXISTS verifications (path TEXT PRIMARY KEY, verified_at TEXT NOT NULL);
