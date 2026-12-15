//! Faces and people. A face's area is stored relative to its upright photo (0 to 1), so that any decoding size
//! finds it again; its vector is little-endian f32 bytes. Photos scanned without any face are remembered too, so
//! that they are not scanned again.

use anyhow::Result;
use cleanroom_api::{MediaItem, MediaPage, Person, MAX_PAGE};
use sqlx::Row;

use crate::{MediaRow, Store};

const MEDIA_COLUMNS: &str =
    "m.path, m.kind, m.size, m.date, m.camera, m.width, m.height, m.lat, m.lon, m.favorite, m.rating, m.tags, m.caption";

/// A face as found by the detector, ready to be stored.
pub struct NewFace {
    /// x, y, width, height, relative to the upright photo.
    pub area: [f64; 4],
    pub score: f64,
    pub vector: Vec<u8>,
}

impl Store {
    /// Photos (not videos) not scanned for faces yet, at most `limit`.
    pub async fn unscanned_faces(&self, model: &str, limit: i64) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT m.path FROM media m WHERE m.kind = 'image'
             AND NOT EXISTS (SELECT 1 FROM face_scans s WHERE s.path = m.path AND s.model = $1)
             ORDER BY m.path LIMIT $2")
            .bind(model)
            .bind(limit)
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// (photos scanned, photos in the library).
    pub async fn face_progress(&self, model: &str) -> Result<(i64, i64)> {
        let row = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM face_scans s JOIN media m ON m.path = s.path WHERE s.model = $1),
                    (SELECT COUNT(*) FROM media WHERE kind = 'image')")
            .bind(model)
            .fetch_one(self.pool())
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    /// Records a scanned photo and its faces (none is fine); returns the new faces' ids.
    pub async fn add_faces(&self, model: &str, path: &str, faces: &[NewFace], created: &str) -> Result<Vec<i64>> {
        let mut transaction = self.pool().begin().await?;
        let mut ids = Vec::with_capacity(faces.len());
        for face in faces {
            let id: i64 = sqlx::query(
                "INSERT INTO faces(path, model, x, y, w, h, score, vector, created)
                 VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id")
                .bind(path)
                .bind(model)
                .bind(face.area[0])
                .bind(face.area[1])
                .bind(face.area[2])
                .bind(face.area[3])
                .bind(face.score)
                .bind(face.vector.clone())
                .bind(created)
                .fetch_one(&mut *transaction)
                .await?
                .try_get(0)?;
            ids.push(id);
        }
        sqlx::query("INSERT INTO face_scans(path, model, created) VALUES($1, $2, $3) ON CONFLICT(path, model) DO NOTHING")
            .bind(path)
            .bind(model)
            .bind(created)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(ids)
    }

    /// Faces of a model not attached to anyone yet: (id, vector).
    pub async fn unassigned_faces(&self, model: &str) -> Result<Vec<(i64, Vec<u8>)>> {
        let rows = sqlx::query("SELECT id, vector FROM faces WHERE model = $1 AND person_id IS NULL ORDER BY id")
            .bind(model)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?))).collect()
    }

    /// Faces attached to people: (person, vector).
    pub async fn assigned_faces(&self, model: &str) -> Result<Vec<(i64, Vec<u8>)>> {
        let rows = sqlx::query("SELECT person_id, vector FROM faces WHERE model = $1 AND person_id IS NOT NULL")
            .bind(model)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?))).collect()
    }

    pub async fn create_person(&self, created: &str) -> Result<i64> {
        Ok(sqlx::query("INSERT INTO people(created) VALUES($1) RETURNING id")
            .bind(created)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    pub async fn assign_face(&self, face: i64, person: i64) -> Result<()> {
        sqlx::query("UPDATE faces SET person_id = $1 WHERE id = $2").bind(person).bind(face).execute(self.pool()).await?;
        Ok(())
    }

    /// People with at least `min_faces` faces, most photographed first.
    pub async fn people(&self, min_faces: i64, include_hidden: bool) -> Result<Vec<Person>> {
        let rows = sqlx::query(
            "SELECT p.id, p.name, p.hidden, COUNT(f.id), COUNT(DISTINCT f.path),
                    COALESCE(p.cover_face, (SELECT c.id FROM faces c WHERE c.person_id = p.id ORDER BY c.score DESC, c.w DESC LIMIT 1))
             FROM people p JOIN faces f ON f.person_id = p.id
             GROUP BY p.id, p.name, p.hidden, p.cover_face
             HAVING COUNT(f.id) >= $1
             ORDER BY COUNT(f.id) DESC, p.id")
            .bind(min_faces)
            .fetch_all(self.pool())
            .await?;
        let people: Vec<Person> = rows
            .iter()
            .map(|r| -> Result<Person> {
                Ok(Person {
                    id: r.try_get(0)?,
                    name: r.try_get(1)?,
                    hidden: r.try_get::<i64, _>(2)? != 0,
                    faces: r.try_get(3)?,
                    photos: r.try_get(4)?,
                    cover_face: r.try_get(5)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(people.into_iter().filter(|p| include_hidden || !p.hidden).collect())
    }

    pub async fn person(&self, id: i64) -> Result<Option<Person>> {
        Ok(self.people(1, true).await?.into_iter().find(|p| p.id == id))
    }

    /// Photos showing a person, newest first, without the photos of these (locked) albums.
    pub async fn person_photos(&self, id: i64, offset: i64, limit: i64, hidden_albums: &[i64]) -> Result<MediaPage> {
        let (limit, offset) = (limit.clamp(1, MAX_PAGE), offset.max(0));
        let hide = if hidden_albums.is_empty() {
            String::new()
        } else {
            let ids: Vec<String> = hidden_albums.iter().map(i64::to_string).collect();
            format!(" AND path NOT IN (SELECT path FROM album_items WHERE album_id IN ({}))", ids.join(", "))
        };
        // Safe: built from constants and integer album ids only.
        let total: i64 = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(DISTINCT path) FROM faces WHERE person_id = $1{hide}")))
            .bind(id)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?;
        let hide_media = hide.replace(" AND path NOT IN", " AND m.path NOT IN");
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media m
                           WHERE m.path IN (SELECT path FROM faces WHERE person_id = $1){hide_media}
                           ORDER BY m.date DESC NULLS LAST, m.path LIMIT $2 OFFSET $3");
        let rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await?;
        Ok(MediaPage { items: rows.into_iter().map(MediaItem::from).collect(), total, offset })
    }

    pub async fn update_person(&self, id: i64, name: Option<&str>, hidden: Option<bool>) -> Result<()> {
        sqlx::query("UPDATE people SET name = COALESCE($1, name), hidden = COALESCE($2, hidden) WHERE id = $3")
            .bind(name)
            .bind(hidden.map(i64::from))
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Moves every face of `from` to `into` and forgets `from`.
    pub async fn merge_people(&self, from: i64, into: i64) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        sqlx::query("UPDATE faces SET person_id = $1 WHERE person_id = $2").bind(into).bind(from).execute(&mut *transaction).await?;
        sqlx::query("DELETE FROM people WHERE id = $1").bind(from).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    /// A face's photo and relative area.
    pub async fn face(&self, id: i64) -> Result<Option<(String, [f64; 4])>> {
        let row = sqlx::query("SELECT path, x, y, w, h FROM faces WHERE id = $1").bind(id).fetch_optional(self.pool()).await?;
        row.map(|r| Ok((r.try_get(0)?, [r.try_get(1)?, r.try_get(2)?, r.try_get(3)?, r.try_get(4)?]))).transpose()
    }

    /// The faces found in a photo, with their person's name when they have one.
    pub async fn faces_in(&self, path: &str) -> Result<Vec<cleanroom_api::PhotoFace>> {
        let rows = sqlx::query(
            "SELECT f.id, f.person_id, p.name, f.x, f.y, f.w, f.h FROM faces f LEFT JOIN people p ON p.id = f.person_id
             WHERE f.path = $1 ORDER BY f.x")
            .bind(path)
            .fetch_all(self.pool())
            .await?;
        rows.iter()
            .map(|r| Ok(cleanroom_api::PhotoFace {
                face: r.try_get(0)?,
                person: r.try_get(1)?,
                name: r.try_get(2)?,
                area: [r.try_get(3)?, r.try_get(4)?, r.try_get(5)?, r.try_get(6)?],
            }))
            .collect()
    }

    /// Sets a photo's favourite mark and rating (each only when given).
    pub async fn update_media(&self, path: &str, favorite: Option<bool>, rating: Option<i64>) -> Result<bool> {
        let done = sqlx::query("UPDATE media SET favorite = COALESCE($1, favorite), rating = COALESCE($2, rating) WHERE path = $3")
            .bind(favorite.map(i64::from))
            .bind(rating)
            .bind(path)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Forgets faces of photos that left the library, and people left without faces.
    pub async fn prune_faces(&self) -> Result<()> {
        sqlx::query("DELETE FROM faces WHERE path NOT IN (SELECT path FROM media)").execute(self.pool()).await?;
        sqlx::query("DELETE FROM face_scans WHERE path NOT IN (SELECT path FROM media)").execute(self.pool()).await?;
        sqlx::query("DELETE FROM people WHERE id NOT IN (SELECT person_id FROM faces WHERE person_id IS NOT NULL)")
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Erases every face, person and scan record (the photos are untouched).
    pub async fn erase_faces(&self) -> Result<()> {
        let mut transaction = self.pool().begin().await?;
        for table in ["faces", "people", "face_scans"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}"))).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(())
    }
}
