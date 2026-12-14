-- Albums: ordering, covers, smart albums (saved searches) and nesting; read-only share links.
ALTER TABLE albums ADD COLUMN kind TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE albums ADD COLUMN rules TEXT;
ALTER TABLE albums ADD COLUMN sort TEXT NOT NULL DEFAULT 'date_asc';
ALTER TABLE albums ADD COLUMN position BIGINT;
ALTER TABLE albums ADD COLUMN cover TEXT;
ALTER TABLE albums ADD COLUMN parent_id BIGINT;
ALTER TABLE album_items ADD COLUMN position BIGINT;
CREATE TABLE IF NOT EXISTS shares (
    id BIGSERIAL PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, album_id BIGINT NOT NULL, created_by BIGINT,
    created TEXT NOT NULL, expires TEXT NOT NULL, password_hash TEXT, revoked TEXT
);
