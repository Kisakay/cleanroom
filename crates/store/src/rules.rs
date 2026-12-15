//! Content rules: labels (described by phrases for the search model, or backed by the sensitive picture detector),
//! whether their photos are blurred, the album their photos are sent to, the photos a rule already sent, and the
//! sensitive picture scores.

use std::collections::HashSet;

use anyhow::Result;
use sqlx::Row;

use crate::Store;

/// A label as stored. Phrases are kept one per line.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelRow {
    pub id: i64,
    pub name: String,
    /// `search` (described by phrases) or `sensitive` (the detector's verdict).
    pub kind: String,
    pub prompts: Vec<String>,
    pub blur: bool,
    pub album_id: Option<i64>,
    pub position: i64,
}

impl Store {
    pub async fn labels(&self) -> Result<Vec<LabelRow>> {
        let rows = sqlx::query("SELECT id, name, kind, prompts, blur, album_id, position FROM labels ORDER BY position, id")
            .fetch_all(self.pool())
            .await?;
        rows.iter()
            .map(|r| {
                let prompts: String = r.try_get(3)?;
                Ok(LabelRow {
                    id: r.try_get(0)?,
                    name: r.try_get(1)?,
                    kind: r.try_get(2)?,
                    prompts: prompts.lines().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect(),
                    blur: r.try_get::<i64, _>(4)? != 0,
                    album_id: r.try_get(5)?,
                    position: r.try_get(6)?,
                })
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_label(&self, name: &str, kind: &str, prompts: &[String], blur: bool, album_id: Option<i64>,
                              position: i64, created: &str) -> Result<i64> {
        Ok(sqlx::query(
            "INSERT INTO labels(name, kind, prompts, blur, album_id, position, created)
             VALUES($1, $2, $3, $4, $5, $6, $7) RETURNING id")
            .bind(name)
            .bind(kind)
            .bind(prompts.join("\n"))
            .bind(i64::from(blur))
            .bind(album_id)
            .bind(position)
            .bind(created)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    /// Changes what is given. `album`: `Some(None)` removes the rule's album.
    pub async fn update_label(&self, id: i64, name: Option<&str>, prompts: Option<&[String]>, blur: Option<bool>,
                              album: Option<Option<i64>>) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE labels SET name = COALESCE($1, name), prompts = COALESCE($2, prompts), blur = COALESCE($3, blur)
             WHERE id = $4")
            .bind(name)
            .bind(prompts.map(|p| p.join("\n")))
            .bind(blur.map(i64::from))
            .bind(id)
            .execute(self.pool())
            .await?;
        if let Some(album) = album {
            sqlx::query("UPDATE labels SET album_id = $1 WHERE id = $2").bind(album).bind(id).execute(self.pool()).await?;
            // A new destination starts afresh: every matching photo is sent to it once.
            sqlx::query("DELETE FROM rule_matches WHERE label_id = $1").bind(id).execute(self.pool()).await?;
        }
        Ok(done.rows_affected() == 1)
    }

    pub async fn remove_label(&self, id: i64) -> Result<bool> {
        sqlx::query("DELETE FROM rule_matches WHERE label_id = $1").bind(id).execute(self.pool()).await?;
        let done = sqlx::query("DELETE FROM labels WHERE id = $1").bind(id).execute(self.pool()).await?;
        Ok(done.rows_affected() == 1)
    }

    /// Photos a rule already sent to its album.
    pub async fn rule_matches(&self, label: i64) -> Result<HashSet<String>> {
        let rows = sqlx::query("SELECT path FROM rule_matches WHERE label_id = $1").bind(label).fetch_all(self.pool()).await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    pub async fn record_rule_matches(&self, label: i64, paths: &[String]) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        for path in paths {
            sqlx::query("INSERT INTO rule_matches(label_id, path) VALUES($1, $2) ON CONFLICT(label_id, path) DO NOTHING")
                .bind(label)
                .bind(path)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    // ------------------------------------------------------------------ sensitive pictures

    /// Photos without a sensitivity score for this model yet, at most `limit`.
    pub async fn unscored_sensitivity(&self, model: &str, limit: i64) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT m.path FROM media m WHERE m.kind = 'image'
             AND NOT EXISTS (SELECT 1 FROM sensitivity s WHERE s.path = m.path AND s.model = $1)
             ORDER BY m.path LIMIT $2")
            .bind(model)
            .bind(limit)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// Scores, from 0 to 1; a negative score marks a photo that could not be read.
    pub async fn put_sensitivity(&self, model: &str, scores: &[(String, f64)], created: &str) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        for (path, score) in scores {
            sqlx::query(
                "INSERT INTO sensitivity(path, model, score, created) VALUES($1, $2, $3, $4)
                 ON CONFLICT(path, model) DO UPDATE SET score = excluded.score, created = excluded.created")
                .bind(path)
                .bind(model)
                .bind(score)
                .bind(created)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// (photos scored, photos in the library, photos at or above `threshold`).
    pub async fn sensitivity_progress(&self, model: &str, threshold: f64) -> Result<(i64, i64, i64)> {
        let row = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM sensitivity s JOIN media m ON m.path = s.path WHERE s.model = $1),
                    (SELECT COUNT(*) FROM media WHERE kind = 'image'),
                    (SELECT COUNT(*) FROM sensitivity s JOIN media m ON m.path = s.path WHERE s.model = $1 AND s.score >= $2)")
            .bind(model)
            .bind(threshold)
            .fetch_one(self.pool())
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    /// Photos scoring at least `threshold`, most certain first: (path, score).
    pub async fn sensitive_photos(&self, model: &str, threshold: f64) -> Result<Vec<(String, f64)>> {
        let rows = sqlx::query(
            "SELECT s.path, s.score FROM sensitivity s JOIN media m ON m.path = s.path
             WHERE s.model = $1 AND s.score >= $2 ORDER BY s.score DESC, s.path")
            .bind(model)
            .bind(threshold)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?))).collect()
    }
}
