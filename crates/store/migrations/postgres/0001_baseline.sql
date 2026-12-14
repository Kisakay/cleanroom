-- Cleanroom 3.0 catalogue (schema version 1).
-- PostgreSQL version: same tables and columns, with PostgreSQL types.

CREATE TABLE IF NOT EXISTS known (
    sha TEXT PRIMARY KEY, size BIGINT NOT NULL, canonical TEXT NOT NULL, capture_date TEXT, date_source TEXT,
    master BIGINT NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS known_canonical ON known(canonical);
CREATE TABLE IF NOT EXISTS imports (
    id BIGSERIAL PRIMARY KEY, source TEXT NOT NULL, size BIGINT NOT NULL, mtime_ns BIGINT NOT NULL,
    sha TEXT NOT NULL, destination TEXT NOT NULL, status TEXT NOT NULL, imported_at TEXT, reason TEXT,
    UNIQUE(source, size, mtime_ns)
);
CREATE INDEX IF NOT EXISTS imports_destination ON imports(destination);
CREATE TABLE IF NOT EXISTS archives (
    source TEXT PRIMARY KEY, size BIGINT, mtime_ns BIGINT, sha TEXT, extraction TEXT,
    incomplete BIGINT NOT NULL DEFAULT 0, declined BIGINT NOT NULL DEFAULT 0, imported BIGINT NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS fingerprints (
    sha TEXT PRIMARY KEY, algo BIGINT NOT NULL, kind TEXT, width BIGINT, height BIGINT, phash BIGINT,
    dhash BIGINT, detail DOUBLE PRECISION, taken TEXT, subsec TEXT, camera TEXT, duration DOUBLE PRECISION, pixel TEXT
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS zip_passwords (password TEXT PRIMARY KEY, added TEXT);
CREATE TABLE IF NOT EXISTS rejected (sha TEXT PRIMARY KEY, name TEXT, added TEXT);
CREATE TABLE IF NOT EXISTS import_runs (
    id BIGSERIAL PRIMARY KEY, started TEXT, finished TEXT, source TEXT, unique_count BIGINT, duplicates BIGINT,
    rejected BIGINT, bytes BIGINT, saved_bytes BIGINT, errors BIGINT
);
CREATE TABLE IF NOT EXISTS media (
    path TEXT PRIMARY KEY, size BIGINT, mtime_ns BIGINT, kind TEXT, date TEXT, taken TEXT, camera TEXT,
    lat DOUBLE PRECISION, lon DOUBLE PRECISION, width BIGINT, height BIGINT, favorite BIGINT NOT NULL DEFAULT 0, sharpness DOUBLE PRECISION,
    screenshot BIGINT, added TEXT, rating BIGINT, tags TEXT, caption TEXT
);
CREATE INDEX IF NOT EXISTS media_date ON media(date);
CREATE TABLE IF NOT EXISTS albums (id BIGSERIAL PRIMARY KEY, name TEXT UNIQUE NOT NULL);
CREATE TABLE IF NOT EXISTS album_items (album_id BIGINT NOT NULL, path TEXT NOT NULL, PRIMARY KEY(album_id, path));
CREATE TABLE IF NOT EXISTS pairs (
    id BIGSERIAL PRIMARY KEY, keep_sha TEXT NOT NULL, keep_path TEXT NOT NULL, other_sha TEXT NOT NULL,
    other_path TEXT NOT NULL, reason TEXT NOT NULL, status TEXT NOT NULL, created TEXT, from_keep TEXT,
    from_other TEXT, batch TEXT, UNIQUE(keep_sha, other_sha)
);
CREATE TABLE IF NOT EXISTS exclusions (sha_a TEXT NOT NULL, sha_b TEXT NOT NULL, PRIMARY KEY(sha_a, sha_b));
CREATE TABLE IF NOT EXISTS verifications (path TEXT PRIMARY KEY, verified_at TEXT NOT NULL);
