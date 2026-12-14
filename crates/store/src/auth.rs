//! Accounts, devices, sessions, sign-in challenges and the audit log.
//!
//! Times are UTC strings (`YYYY-MM-DDTHH:MM:SSZ`), so that expiry checks compare correctly as text on both
//! databases. Nothing secret is stored in clear: the caller passes password hashes and token hashes.

use anyhow::Result;
use sqlx::{FromRow, Row};

use crate::Store;

#[derive(Clone, Debug, FromRow)]
pub struct UserRecord {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: String,
    pub totp_secret: Option<String>,
    pub totp_enabled: i64,
    pub totp_last_step: Option<i64>,
    pub disabled: i64,
}

#[derive(Clone, Debug, FromRow)]
pub struct DeviceRecord {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub public_key: String,
    pub scopes: String,
    pub created: String,
    pub last_used: Option<String>,
    pub revoked: Option<String>,
}

/// A valid session, with its account.
#[derive(Clone, Debug, FromRow)]
pub struct SessionRecord {
    pub user_id: i64,
    pub username: String,
    pub role: String,
    pub device_id: Option<i64>,
    pub scopes: String,
    pub expires: String,
}

#[derive(Clone, Debug, FromRow)]
pub struct AuditRecord {
    pub id: i64,
    pub at: String,
    pub user_id: Option<i64>,
    pub action: String,
    pub detail: Option<String>,
}

const USER_COLUMNS: &str = "id, username, password_hash, role, totp_secret, totp_enabled, totp_last_step, disabled";

impl Store {
    pub async fn user_count(&self) -> Result<i64> {
        Ok(sqlx::query("SELECT COUNT(*) FROM users").fetch_one(self.pool()).await?.try_get(0)?)
    }

    pub async fn create_user(&self, username: &str, password_hash: &str, role: &str, created: &str) -> Result<i64> {
        Ok(sqlx::query("INSERT INTO users(username, password_hash, role, created) VALUES($1, $2, $3, $4) RETURNING id")
            .bind(username)
            .bind(password_hash)
            .bind(role)
            .bind(created)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    pub async fn user_by_name(&self, username: &str) -> Result<Option<UserRecord>> {
        Ok(sqlx::query_as::<_, UserRecord>(sqlx::AssertSqlSafe(format!(
            "SELECT {USER_COLUMNS} FROM users WHERE username = $1")))
            .bind(username)
            .fetch_optional(self.pool())
            .await?)
    }

    pub async fn user(&self, id: i64) -> Result<Option<UserRecord>> {
        Ok(sqlx::query_as::<_, UserRecord>(sqlx::AssertSqlSafe(format!("SELECT {USER_COLUMNS} FROM users WHERE id = $1")))
            .bind(id)
            .fetch_optional(self.pool())
            .await?)
    }

    pub async fn users(&self) -> Result<Vec<UserRecord>> {
        Ok(sqlx::query_as::<_, UserRecord>(sqlx::AssertSqlSafe(format!("SELECT {USER_COLUMNS} FROM users ORDER BY id")))
            .fetch_all(self.pool())
            .await?)
    }

    /// Disables or re-enables an account; a disabled account's sessions stop working at once.
    pub async fn set_user_disabled(&self, id: i64, disabled: bool) -> Result<bool> {
        let done = sqlx::query("UPDATE users SET disabled = $1 WHERE id = $2 AND role <> 'owner'")
            .bind(i64::from(disabled))
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn set_password(&self, id: i64, password_hash: &str) -> Result<()> {
        sqlx::query("UPDATE users SET password_hash = $1 WHERE id = $2").bind(password_hash).bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Ends every session of an account except one (after a password change).
    pub async fn delete_other_sessions(&self, user_id: i64, keep_token_hash: &str) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND token_hash <> $2")
            .bind(user_id)
            .bind(keep_token_hash)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Stores a pending or active TOTP secret; `None` removes it.
    pub async fn set_totp(&self, user_id: i64, secret: Option<&str>, enabled: bool) -> Result<()> {
        sqlx::query("UPDATE users SET totp_secret = $1, totp_enabled = $2, totp_last_step = NULL WHERE id = $3")
            .bind(secret)
            .bind(i64::from(enabled))
            .bind(user_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Turns on a pending TOTP secret, keeping the record of the code used to confirm it.
    pub async fn enable_totp(&self, user_id: i64) -> Result<()> {
        sqlx::query("UPDATE users SET totp_enabled = 1 WHERE id = $1 AND totp_secret IS NOT NULL")
            .bind(user_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Records the time step of an accepted TOTP code. Returns false when that step (or a later one) was already
    /// used: a code is accepted once only.
    pub async fn use_totp_step(&self, user_id: i64, step: i64) -> Result<bool> {
        let done = sqlx::query("UPDATE users SET totp_last_step = $1
                                WHERE id = $2 AND (totp_last_step IS NULL OR totp_last_step < $1)")
            .bind(step)
            .bind(user_id)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn create_device(&self, user_id: i64, name: &str, public_key: &str, scopes: &str, created: &str)
                               -> Result<i64> {
        Ok(sqlx::query("INSERT INTO devices(user_id, name, public_key, scopes, created) VALUES($1, $2, $3, $4, $5)
                        RETURNING id")
            .bind(user_id)
            .bind(name)
            .bind(public_key)
            .bind(scopes)
            .bind(created)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    pub async fn device(&self, id: i64) -> Result<Option<DeviceRecord>> {
        Ok(sqlx::query_as::<_, DeviceRecord>(
            "SELECT id, user_id, name, public_key, scopes, created, last_used, revoked FROM devices WHERE id = $1")
            .bind(id)
            .fetch_optional(self.pool())
            .await?)
    }

    pub async fn devices(&self, user_id: i64) -> Result<Vec<DeviceRecord>> {
        Ok(sqlx::query_as::<_, DeviceRecord>(
            "SELECT id, user_id, name, public_key, scopes, created, last_used, revoked FROM devices
             WHERE user_id = $1 ORDER BY id")
            .bind(user_id)
            .fetch_all(self.pool())
            .await?)
    }

    /// Revokes a device of this account and ends its sessions. Returns false if there is no such device.
    pub async fn revoke_device(&self, id: i64, user_id: i64, at: &str) -> Result<bool> {
        let done = sqlx::query("UPDATE devices SET revoked = $1 WHERE id = $2 AND user_id = $3 AND revoked IS NULL")
            .bind(at)
            .bind(id)
            .bind(user_id)
            .execute(self.pool())
            .await?;
        sqlx::query("DELETE FROM sessions WHERE device_id = $1").bind(id).execute(self.pool()).await?;
        sqlx::query("DELETE FROM challenges WHERE device_id = $1").bind(id).execute(self.pool()).await?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn touch_device(&self, id: i64, at: &str) -> Result<()> {
        sqlx::query("UPDATE devices SET last_used = $1 WHERE id = $2").bind(at).bind(id).execute(self.pool()).await?;
        Ok(())
    }

    pub async fn create_session(&self, token_hash: &str, user_id: i64, device_id: Option<i64>, scopes: &str,
                                created: &str, expires: &str) -> Result<()> {
        sqlx::query("INSERT INTO sessions(token_hash, user_id, device_id, scopes, created, expires)
                     VALUES($1, $2, $3, $4, $5, $6)")
            .bind(token_hash)
            .bind(user_id)
            .bind(device_id)
            .bind(scopes)
            .bind(created)
            .bind(expires)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The session behind a token hash, if it has not expired, its account is enabled and its device (if any) is
    /// not revoked. Marks it as used.
    pub async fn session(&self, token_hash: &str, now: &str) -> Result<Option<SessionRecord>> {
        let session = sqlx::query_as::<_, SessionRecord>(
            "SELECT s.user_id, u.username, u.role, s.device_id, s.scopes, s.expires
             FROM sessions s JOIN users u ON u.id = s.user_id LEFT JOIN devices d ON d.id = s.device_id
             WHERE s.token_hash = $1 AND s.expires > $2 AND u.disabled = 0 AND d.revoked IS NULL")
            .bind(token_hash)
            .bind(now)
            .fetch_optional(self.pool())
            .await?;
        if session.is_some() {
            sqlx::query("UPDATE sessions SET last_used = $1 WHERE token_hash = $2")
                .bind(now)
                .bind(token_hash)
                .execute(self.pool())
                .await?;
        }
        Ok(session)
    }

    pub async fn delete_session(&self, token_hash: &str) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1").bind(token_hash).execute(self.pool()).await?;
        Ok(())
    }

    /// Ends every session of an account (password or TOTP change).
    pub async fn delete_sessions_of(&self, user_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE user_id = $1").bind(user_id).execute(self.pool()).await?;
        Ok(())
    }

    pub async fn create_challenge(&self, nonce: &str, device_id: i64, expires: &str, now: &str) -> Result<()> {
        sqlx::query("DELETE FROM challenges WHERE expires <= $1").bind(now).execute(self.pool()).await?;
        sqlx::query("INSERT INTO challenges(nonce, device_id, expires) VALUES($1, $2, $3)")
            .bind(nonce)
            .bind(device_id)
            .bind(expires)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Consumes a challenge: it can be used once, before it expires, and only by the device it was issued to.
    pub async fn take_challenge(&self, nonce: &str, device_id: i64, now: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM challenges WHERE nonce = $1 AND device_id = $2 AND expires > $3")
            .bind(nonce)
            .bind(device_id)
            .bind(now)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn audit(&self, at: &str, user_id: Option<i64>, action: &str, detail: Option<&str>) -> Result<()> {
        sqlx::query("INSERT INTO audit(at, user_id, action, detail) VALUES($1, $2, $3, $4)")
            .bind(at)
            .bind(user_id)
            .bind(action)
            .bind(detail)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Most recent entries first.
    pub async fn audit_log(&self, limit: i64) -> Result<Vec<AuditRecord>> {
        Ok(sqlx::query_as::<_, AuditRecord>("SELECT id, at, user_id, action, detail FROM audit ORDER BY id DESC LIMIT $1")
            .bind(limit.clamp(1, 1000))
            .fetch_all(self.pool())
            .await?)
    }
}
