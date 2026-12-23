//! Text read in photos (OCR): one row per photo and model, an empty text for a photo that shows none (or could not be
//! read), so the scan knows what it has done.

use anyhow::Result;
use sqlx::Row;

use crate::Store;

impl Store {
    /// Photos the model has not read yet, at most `limit`.
    pub async fn unread_ocr(&self, model: &str, limit: i64) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT m.path FROM media m WHERE m.kind = 'image'
             AND NOT EXISTS (SELECT 1 FROM ocr_text o WHERE o.path = m.path AND o.model = $1)
             ORDER BY m.path LIMIT $2")
            .bind(model)
            .bind(limit)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// The text read in each photo (empty when it shows none).
    pub async fn put_ocr(&self, model: &str, texts: &[(String, String)], created: &str) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        for (path, text) in texts {
            sqlx::query(
                "INSERT INTO ocr_text(path, model, text, created) VALUES($1, $2, $3, $4)
                 ON CONFLICT(path, model) DO UPDATE SET text = excluded.text, created = excluded.created")
                .bind(path)
                .bind(model)
                .bind(text)
                .bind(created)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// (photos read, photos in all, photos with some text).
    pub async fn ocr_progress(&self, model: &str) -> Result<(i64, i64, i64)> {
        let row = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM ocr_text o JOIN media m ON m.path = o.path WHERE o.model = $1),
                    (SELECT COUNT(*) FROM media WHERE kind = 'image'),
                    (SELECT COUNT(*) FROM ocr_text o JOIN media m ON m.path = o.path WHERE o.model = $1 AND o.text <> '')")
            .bind(model)
            .fetch_one(self.pool())
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    /// Photos whose text contains every one of `terms` (lowercase; any model), newest first, at most `limit`.
    pub async fn ocr_matches(&self, terms: &[String], limit: i64) -> Result<Vec<String>> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let conditions: Vec<String> =
            (1..=terms.len()).map(|i| format!("LOWER(o.text) LIKE ${i} ESCAPE '\\'")).collect();
        let sql = format!(
            "SELECT m.path, MAX(m.date) FROM ocr_text o JOIN media m ON m.path = o.path WHERE {}
             GROUP BY m.path ORDER BY MAX(m.date) DESC, m.path LIMIT ${}",
            conditions.join(" AND "),
            terms.len() + 1
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for term in terms {
            let escaped = term.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            query = query.bind(format!("%{escaped}%"));
        }
        let rows = query.bind(limit).fetch_all(self.pool()).await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// The text read in one photo, if any.
    pub async fn ocr_text(&self, path: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT text FROM ocr_text WHERE path = $1 AND text <> '' ORDER BY created DESC LIMIT 1")
            .bind(path)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.map(|r| r.try_get(0)).transpose()?)
    }
}
