-- Background jobs run by the server, kept so that their history survives a restart.
CREATE TABLE IF NOT EXISTS jobs (
    id BIGSERIAL PRIMARY KEY, kind TEXT NOT NULL, source TEXT, sensitivity TEXT, priority BIGINT NOT NULL DEFAULT 0,
    state TEXT NOT NULL, created TEXT NOT NULL, started TEXT, finished TEXT, error TEXT, report TEXT
);
CREATE INDEX IF NOT EXISTS jobs_state ON jobs(state);
