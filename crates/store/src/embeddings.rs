//! Vectors of the AI search: one per photo and model, stored as little-endian f32 bytes. An empty vector marks a
//! photo the indexer could not read, so that it is not retried at every run.

use anyhow::Result;
use cleanroom_api::MediaItem;
use sqlx::Row;

use crate::{MediaRow, Store};

const MEDIA_COLUMNS: &str =
    "m.path, m.kind, m.size, m.date, m.camera, m.width, m.height, m.lat, m.lon, m.favorite, m.rating, m.tags, m.caption";

impl Store {
    /// Photos (not videos) without a vector for this model yet, at most `limit`.
    pub async fn unindexed_images(&self, model: &str, limit: i64) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT m.path FROM media m WHERE m.kind = 'image'
             AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.path = m.path AND e.model = $1)
             ORDER BY m.path LIMIT $2")
            .bind(model)
            .bind(limit)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// (photos with a usable vector, photos in the library).
    pub async fn index_progress(&self, model: &str) -> Result<(i64, i64)> {
        let row = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM embeddings e JOIN media m ON m.path = e.path
                     WHERE e.model = $1 AND m.kind = 'image' AND LENGTH(e.vector) > 0),
                    (SELECT COUNT(*) FROM media WHERE kind = 'image')")
            .bind(model)
            .fetch_one(self.pool())
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    pub async fn put_embeddings(&self, model: &str, vectors: &[(String, Vec<u8>)], created: &str) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        for (path, vector) in vectors {
            sqlx::query(
                "INSERT INTO embeddings(path, model, vector, created) VALUES($1, $2, $3, $4)
                 ON CONFLICT(path, model) DO UPDATE SET vector = excluded.vector, created = excluded.created")
                .bind(path)
                .bind(model)
                .bind(vector.clone())
                .bind(created)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Every usable vector of a model, with its photo.
    pub async fn embeddings(&self, model: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let rows = sqlx::query(
            "SELECT e.path, e.vector FROM embeddings e JOIN media m ON m.path = e.path
             WHERE e.model = $1 AND LENGTH(e.vector) > 0")
            .bind(model)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?))).collect()
    }

    /// Forgets the vectors of photos that left the library (deleted, or moved to another path).
    pub async fn prune_embeddings(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM embeddings WHERE path NOT IN (SELECT path FROM media)")
            .execute(self.pool())
            .await?
            .rows_affected())
    }

    /// Media items in the order of `paths` (unknown paths are left out).
    pub async fn media_by_paths(&self, paths: &[String]) -> Result<Vec<MediaItem>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let marks: Vec<String> = (1..=paths.len()).map(|i| format!("${i}")).collect();
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media m WHERE m.path IN ({})", marks.join(", "));
        let mut query = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql));
        for path in paths {
            query = query.bind(path);
        }
        let mut found: std::collections::HashMap<String, MediaItem> =
            query.fetch_all(self.pool()).await?.into_iter().map(MediaItem::from).map(|m| (m.path.clone(), m)).collect();
        Ok(paths.iter().filter_map(|p| found.remove(p)).collect())
    }
}
