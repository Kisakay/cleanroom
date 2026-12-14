-- Accounts, enrolled devices, sessions, one-time sign-in challenges and the audit log.
-- Secrets are never stored in clear: passwords are Argon2id hashes, session tokens are SHA-256 hashes.
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY, username TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL, role TEXT NOT NULL,
    totp_secret TEXT, totp_enabled INTEGER NOT NULL DEFAULT 0, totp_last_step INTEGER, created TEXT NOT NULL,
    disabled INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS devices (
    id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), name TEXT NOT NULL,
    public_key TEXT NOT NULL, scopes TEXT NOT NULL, created TEXT NOT NULL, last_used TEXT, revoked TEXT
);
CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY, token_hash TEXT NOT NULL UNIQUE, user_id INTEGER NOT NULL REFERENCES users(id),
    device_id INTEGER REFERENCES devices(id), scopes TEXT NOT NULL, created TEXT NOT NULL, expires TEXT NOT NULL,
    last_used TEXT
);
CREATE TABLE IF NOT EXISTS challenges (
    nonce TEXT PRIMARY KEY, device_id INTEGER NOT NULL REFERENCES devices(id), expires TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY, at TEXT NOT NULL, user_id INTEGER, action TEXT NOT NULL, detail TEXT
);
