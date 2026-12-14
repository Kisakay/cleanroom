-- Face recognition: faces found in photos (with their vector), the people they are grouped into, and the photos
-- already scanned (with or without faces). Biometric data: an administrator can erase all of it at once.
CREATE TABLE IF NOT EXISTS people (
    id BIGSERIAL PRIMARY KEY, name TEXT, cover_face BIGINT, hidden BIGINT NOT NULL DEFAULT 0, created TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS faces (
    id BIGSERIAL PRIMARY KEY, path TEXT NOT NULL, model TEXT NOT NULL, x DOUBLE PRECISION NOT NULL, y DOUBLE PRECISION NOT NULL, w DOUBLE PRECISION NOT NULL,
    h DOUBLE PRECISION NOT NULL, score DOUBLE PRECISION NOT NULL, vector BYTEA NOT NULL, person_id BIGINT, created TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS faces_person ON faces(person_id);
CREATE INDEX IF NOT EXISTS faces_path ON faces(path);
CREATE TABLE IF NOT EXISTS face_scans (path TEXT NOT NULL, model TEXT NOT NULL, created TEXT NOT NULL, PRIMARY KEY(path, model));
