-- Content rules: user-editable labels (described by phrases, or the sensitive picture detector), whether their
-- photos are blurred, and an album their photos are sent to; the photos a rule already sent (so that one taken out of
-- the album by hand stays out); and the sensitive picture scores.
CREATE TABLE IF NOT EXISTS labels (
    id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'search', prompts TEXT NOT NULL DEFAULT '',
    blur BIGINT NOT NULL DEFAULT 0, album_id BIGINT, position BIGINT NOT NULL DEFAULT 0, created TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rule_matches (label_id BIGINT NOT NULL, path TEXT NOT NULL, PRIMARY KEY(label_id, path));
CREATE TABLE IF NOT EXISTS sensitivity (
    path TEXT NOT NULL, model TEXT NOT NULL, score DOUBLE PRECISION NOT NULL, created TEXT NOT NULL, PRIMARY KEY(path, model)
);
