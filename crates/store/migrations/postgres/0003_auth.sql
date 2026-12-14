-- Accounts, enrolled devices, sessions, one-time sign-in challenges and the audit log.
-- Secrets are never stored in clear: passwords are Argon2id hashes, session tokens are SHA-256 hashes.
CREATE TABLE IF NOT EXISTS users (
    id BIGSERIAL PRIMARY KEY, username TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL, role TEXT NOT NULL,
    totp_secret TEXT, totp_enabled BIGINT NOT NULL DEFAULT 0, totp_last_step BIGINT, created TEXT NOT NULL,
    disabled BIGINT NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS devices (
    id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users(id), name TEXT NOT NULL,
    public_key TEXT NOT NULL, scopes TEXT NOT NULL, created TEXT NOT NULL, last_used TEXT, revoked TEXT
);
CREATE TABLE IF NOT EXISTS sessions (
    id BIGSERIAL PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, user_id BIGINT NOT NULL REFERENCES users(id),
    device_id BIGINT REFERENCES devices(id), scopes TEXT NOT NULL, created TEXT NOT NULL, expires TEXT NOT NULL,
    last_used TEXT
);
CREATE TABLE IF NOT EXISTS challenges (
    nonce TEXT PRIMARY KEY, device_id BIGINT NOT NULL REFERENCES devices(id), expires TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit (
    id BIGSERIAL PRIMARY KEY, at TEXT NOT NULL, user_id BIGINT, action TEXT NOT NULL, detail TEXT
);
