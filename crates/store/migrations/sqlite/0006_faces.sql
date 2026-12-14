-- Face recognition: faces found in photos (with their vector), the people they are grouped into, and the photos
-- already scanned (with or without faces). Biometric data: an administrator can erase all of it at once.
CREATE TABLE IF NOT EXISTS people (
    id INTEGER PRIMARY KEY, name TEXT, cover_face INTEGER, hidden INTEGER NOT NULL DEFAULT 0, created TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS faces (
    id INTEGER PRIMARY KEY, path TEXT NOT NULL, model TEXT NOT NULL, x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL,
    h REAL NOT NULL, score REAL NOT NULL, vector BLOB NOT NULL, person_id INTEGER, created TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS faces_person ON faces(person_id);
CREATE INDEX IF NOT EXISTS faces_path ON faces(path);
CREATE TABLE IF NOT EXISTS face_scans (path TEXT NOT NULL, model TEXT NOT NULL, created TEXT NOT NULL, PRIMARY KEY(path, model));
