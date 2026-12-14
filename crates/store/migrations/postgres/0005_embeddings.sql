-- AI search: one vector per photo and model (little-endian f32; empty when the photo could not be read).
CREATE TABLE IF NOT EXISTS embeddings (
    path TEXT NOT NULL, model TEXT NOT NULL, vector BYTEA NOT NULL, created TEXT NOT NULL, PRIMARY KEY(path, model)
);
