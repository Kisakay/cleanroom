-- Albums: ordering, covers, smart albums (saved searches) and nesting; read-only share links.
ALTER TABLE albums ADD COLUMN kind TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE albums ADD COLUMN rules TEXT;
ALTER TABLE albums ADD COLUMN sort TEXT NOT NULL DEFAULT 'date_asc';
ALTER TABLE albums ADD COLUMN position INTEGER;
ALTER TABLE albums ADD COLUMN cover TEXT;
ALTER TABLE albums ADD COLUMN parent_id INTEGER;
ALTER TABLE album_items ADD COLUMN position INTEGER;
CREATE TABLE IF NOT EXISTS shares (
    id INTEGER PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, album_id INTEGER NOT NULL, created_by INTEGER,
    created TEXT NOT NULL, expires TEXT NOT NULL, password_hash TEXT, revoked TEXT
);
