//! Albums (manual and smart), their order and cover, and read-only share links.
//!
//! A smart album stores a saved search (`SmartRules`, as JSON); its content is computed from the media table each
//! time, so it follows the library by itself. SQL is assembled only from constant fragments; every value comes in
//! as a bound parameter.

use anyhow::{bail, Result};
use cleanroom_api::{Album, AlbumOrder, AlbumSort, MediaItem, MediaPage, SmartRules, UpdateAlbum, MAX_PAGE};
use sqlx::any::AnyArguments;
use sqlx::{Arguments, FromRow, Row};

use crate::{MediaRow, Store};

/// A WHERE clause and its arguments, numbered from `$first`.
struct Filter {
    sql: String,
    arguments: AnyArguments,
    next: usize,
}

impl Filter {
    fn new(first: usize) -> Self {
        Self { sql: String::new(), arguments: AnyArguments::default(), next: first }
    }

    fn add<T>(&mut self, condition: &str, value: T)
    where
        T: for<'q> sqlx::Encode<'q, sqlx::Any> + sqlx::Type<sqlx::Any> + Send + 'static,
    {
        let condition = condition.replace('?', &format!("${}", self.next));
        self.next += 1;
        self.sql.push_str(if self.sql.is_empty() { " WHERE " } else { " AND " });
        self.sql.push_str(&condition);
        let _ = self.arguments.add(value);
    }

    fn constant(&mut self, condition: &str) {
        self.sql.push_str(if self.sql.is_empty() { " WHERE " } else { " AND " });
        self.sql.push_str(condition);
    }
}

fn smart_filter(rules: &SmartRules, first: usize) -> Filter {
    let mut filter = Filter::new(first);
    if let Some(kind) = rules.kind {
        filter.add("m.kind = ?", kind.as_str().to_string());
    }
    if let Some(rating) = rules.min_rating {
        filter.add("m.rating >= ?", rating);
    }
    match rules.favorite {
        Some(true) => filter.constant("m.favorite <> 0"),
        Some(false) => filter.constant("m.favorite = 0"),
        None => {}
    }
    if let Some(camera) = &rules.camera {
        filter.add("m.camera = ?", camera.clone());
    }
    if let Some(tag) = &rules.tag {
        filter.add("m.tags LIKE ?", format!("%,{},%", tag.trim().to_lowercase()));
    }
    if let Some(period) = &rules.period {
        filter.add("m.date LIKE ?", format!("{}%", period.trim()));
    }
    filter
}

fn order_by(sort: AlbumSort, manual: bool) -> &'static str {
    match sort {
        AlbumSort::DateDesc => "m.date DESC NULLS LAST, m.path",
        AlbumSort::Name => "m.path",
        // The file name: the path without what rtrim keeps (everything up to the last '/'), in SQL both SQLite
        // and PostgreSQL accept.
        AlbumSort::FileName => "replace(m.path, rtrim(m.path, replace(m.path, '/', '')), ''), m.path",
        AlbumSort::Largest => "m.size DESC NULLS LAST, m.path",
        AlbumSort::Manual if manual => "i.position ASC NULLS LAST, m.date ASC NULLS LAST, m.path",
        _ => "m.date ASC NULLS LAST, m.path",
    }
}

#[derive(FromRow)]
struct AlbumRow {
    id: i64,
    name: String,
    kind: String,
    rules: Option<String>,
    sort: String,
    cover: Option<String>,
    parent_id: Option<i64>,
    position: Option<i64>,
    locked: i64,
}

const MEDIA_COLUMNS: &str =
    "m.path, m.kind, m.size, m.date, m.camera, m.width, m.height, m.lat, m.lon, m.favorite, m.rating, m.tags, m.caption";

#[derive(Clone, Debug, FromRow)]
pub struct ShareRecord {
    pub id: i64,
    pub album_id: i64,
    pub expires: String,
    pub password_hash: Option<String>,
    pub revoked: Option<String>,
}

impl Store {
    async fn album_row(&self, id: i64) -> Result<Option<AlbumRow>> {
        Ok(sqlx::query_as::<_, AlbumRow>(
            "SELECT id, name, kind, rules, sort, cover, parent_id, position, CASE WHEN password_hash IS NULL THEN 0 ELSE 1 END AS locked FROM albums WHERE id = $1")
            .bind(id)
            .fetch_optional(self.pool())
            .await?)
    }

    /// The cover chosen by hand while it is still in the album, else the best-rated photo (then the oldest).
    async fn album_cover(&self, row: &AlbumRow, rules: Option<&SmartRules>) -> Result<Option<String>> {
        const BEST: &str = " ORDER BY (m.kind = 'image') DESC, m.rating DESC NULLS LAST, m.date ASC NULLS LAST, m.path LIMIT 1";
        if row.kind == "smart" {
            let filter = smart_filter(rules.unwrap_or(&SmartRules::default()), 1);
            if let Some(chosen) = &row.cover {
                let mut check = smart_filter(rules.unwrap_or(&SmartRules::default()), 1);
                check.add("m.path = ?", chosen.clone());
                let sql = format!("SELECT m.path FROM media m{}", check.sql);
                if sqlx::query_with(sqlx::AssertSqlSafe(sql), check.arguments).fetch_optional(self.pool()).await?.is_some() {
                    return Ok(Some(chosen.clone()));
                }
            }
            let sql = format!("SELECT m.path FROM media m{}{BEST}", filter.sql);
            let row = sqlx::query_with(sqlx::AssertSqlSafe(sql), filter.arguments).fetch_optional(self.pool()).await?;
            return Ok(row.map(|r| r.try_get(0)).transpose()?);
        }
        if let Some(chosen) = &row.cover {
            let present = sqlx::query("SELECT 1 FROM album_items WHERE album_id = $1 AND path = $2")
                .bind(row.id)
                .bind(chosen)
                .fetch_optional(self.pool())
                .await?;
            if present.is_some() {
                return Ok(Some(chosen.clone()));
            }
        }
        let sql = format!("SELECT m.path FROM album_items i JOIN media m ON m.path = i.path WHERE i.album_id = $1{BEST}");
        let found = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(row.id).fetch_optional(self.pool()).await?;
        Ok(found.map(|r| r.try_get(0)).transpose()?)
    }

    /// Size and date range of an album's content.
    async fn album_summary(&self, row: AlbumRow) -> Result<Album> {
        let rules: Option<SmartRules> = row.rules.as_deref().and_then(|r| serde_json::from_str(r).ok());
        let summary = if row.kind == "smart" {
            let filter = smart_filter(rules.as_ref().unwrap_or(&SmartRules::default()), 1);
            let sql = format!("SELECT COUNT(*), MIN(m.date), MAX(m.date) FROM media m{}", filter.sql);
            sqlx::query_with(sqlx::AssertSqlSafe(sql), filter.arguments).fetch_one(self.pool()).await?
        } else {
            sqlx::query("SELECT COUNT(*), MIN(m.date), MAX(m.date) FROM album_items i JOIN media m ON m.path = i.path
                         WHERE i.album_id = $1")
                .bind(row.id)
                .fetch_one(self.pool())
                .await?
        };
        let cover = self.album_cover(&row, rules.as_ref()).await?;
        Ok(Album {
            id: row.id,
            name: row.name,
            kind: row.kind,
            rules,
            sort: AlbumSort::parse(&row.sort),
            cover,
            parent_id: row.parent_id,
            position: row.position,
            count: summary.try_get(0)?,
            first: summary.try_get(1)?,
            last: summary.try_get(2)?,
            locked: row.locked != 0,
        })
    }

    pub async fn albums(&self, order: AlbumOrder) -> Result<Vec<Album>> {
        let rows = sqlx::query_as::<_, AlbumRow>(
            "SELECT id, name, kind, rules, sort, cover, parent_id, position, CASE WHEN password_hash IS NULL THEN 0 ELSE 1 END AS locked FROM albums")
            .fetch_all(self.pool())
            .await?;
        let mut albums = Vec::with_capacity(rows.len());
        for row in rows {
            albums.push(self.album_summary(row).await?);
        }
        match order {
            AlbumOrder::Name => albums.sort_by_key(|a| a.name.to_lowercase()),
            AlbumOrder::Newest => albums.sort_by(|a, b| b.last.cmp(&a.last).then(a.name.cmp(&b.name))),
            AlbumOrder::Oldest => albums.sort_by(|a, b| {
                (a.first.is_none(), &a.first).cmp(&(b.first.is_none(), &b.first)).then(a.name.cmp(&b.name))
            }),
            AlbumOrder::Count => albums.sort_by(|a, b| b.count.cmp(&a.count).then(a.name.cmp(&b.name))),
            AlbumOrder::Manual => albums.sort_by_key(|a| (a.position.is_none(), a.position, a.name.to_lowercase())),
        }
        Ok(albums)
    }

    pub async fn album(&self, id: i64) -> Result<Option<Album>> {
        match self.album_row(id).await? {
            Some(row) => Ok(Some(self.album_summary(row).await?)),
            None => Ok(None),
        }
    }

    pub async fn create_album(&self, name: &str, rules: Option<&SmartRules>, parent_id: Option<i64>) -> Result<i64> {
        let rules = rules.map(serde_json::to_string).transpose()?;
        let kind = if rules.is_some() { "smart" } else { "manual" };
        Ok(sqlx::query("INSERT INTO albums(name, kind, rules, parent_id) VALUES($1, $2, $3, $4) RETURNING id")
            .bind(name)
            .bind(kind)
            .bind(rules)
            .bind(parent_id)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    pub async fn update_album(&self, id: i64, update: &UpdateAlbum) -> Result<()> {
        let rules = update.rules.as_ref().map(serde_json::to_string).transpose()?;
        sqlx::query("UPDATE albums SET name = COALESCE($1, name), sort = COALESCE($2, sort), cover = COALESCE($3, cover),
                                       position = COALESCE($4, position), rules = COALESCE($5, rules)
                     WHERE id = $6")
            .bind(update.name.as_deref())
            .bind(update.sort.map(AlbumSort::as_str))
            .bind(update.cover.as_deref())
            .bind(update.position)
            .bind(rules)
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Removes an album, its item list and its share links. The photos themselves stay in the library.
    pub async fn remove_album(&self, id: i64) -> Result<bool> {
        sqlx::query("DELETE FROM album_items WHERE album_id = $1").bind(id).execute(self.pool()).await?;
        sqlx::query("DELETE FROM shares WHERE album_id = $1").bind(id).execute(self.pool()).await?;
        sqlx::query("UPDATE albums SET parent_id = NULL WHERE parent_id = $1").bind(id).execute(self.pool()).await?;
        let done = sqlx::query("DELETE FROM albums WHERE id = $1").bind(id).execute(self.pool()).await?;
        Ok(done.rows_affected() == 1)
    }

    /// One page of an album, in the album's own order.
    pub async fn album_items(&self, id: i64, offset: i64, limit: i64) -> Result<Option<MediaPage>> {
        let Some(album) = self.album(id).await? else { return Ok(None) };
        let (limit, offset) = (limit.clamp(1, MAX_PAGE), offset.max(0));
        let rows: Vec<MediaRow> = if album.kind == "smart" {
            let mut filter = smart_filter(album.rules.as_ref().unwrap_or(&SmartRules::default()), 1);
            let sql = format!("SELECT {MEDIA_COLUMNS} FROM media m{} ORDER BY {} LIMIT ${} OFFSET ${}", filter.sql,
                              order_by(album.sort, false), filter.next, filter.next + 1);
            let _ = filter.arguments.add(limit);
            let _ = filter.arguments.add(offset);
            sqlx::query_as_with::<_, MediaRow, _>(sqlx::AssertSqlSafe(sql), filter.arguments).fetch_all(self.pool()).await?
        } else {
            let sql = format!("SELECT {MEDIA_COLUMNS} FROM album_items i JOIN media m ON m.path = i.path
                               WHERE i.album_id = $1 ORDER BY {} LIMIT $2 OFFSET $3", order_by(album.sort, true));
            sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
                .bind(id)
                .bind(limit)
                .bind(offset)
                .fetch_all(self.pool())
                .await?
        };
        Ok(Some(MediaPage { items: rows.into_iter().map(MediaItem::from).collect(), total: album.count, offset }))
    }

    /// Adds media to a manual album, after the items already there. Unknown paths are ignored; returns the number
    /// of items added.
    pub async fn add_to_album(&self, id: i64, paths: &[String]) -> Result<u64> {
        let mut added = 0;
        for path in paths {
            let done = sqlx::query(
                "INSERT INTO album_items(album_id, path, position)
                 SELECT $1, m.path, (SELECT COALESCE(MAX(position), 0) + 1 FROM album_items WHERE album_id = $1)
                 FROM media m WHERE m.path = $2
                 ON CONFLICT DO NOTHING")
                .bind(id)
                .bind(path)
                .execute(self.pool())
                .await?;
            added += done.rows_affected();
        }
        Ok(added)
    }

    pub async fn remove_from_album(&self, id: i64, paths: &[String]) -> Result<u64> {
        let mut removed = 0;
        for path in paths {
            removed += sqlx::query("DELETE FROM album_items WHERE album_id = $1 AND path = $2")
                .bind(id)
                .bind(path)
                .execute(self.pool())
                .await?
                .rows_affected();
        }
        Ok(removed)
    }

    /// Sets the manual order: `paths` first, in this order, then the other items as they were.
    pub async fn reorder_album(&self, id: i64, paths: &[String]) -> Result<()> {
        sqlx::query("UPDATE album_items SET position = position + $1 WHERE album_id = $2")
            .bind(paths.len() as i64 + 1)
            .bind(id)
            .execute(self.pool())
            .await?;
        for (index, path) in paths.iter().enumerate() {
            sqlx::query("UPDATE album_items SET position = $1 WHERE album_id = $2 AND path = $3")
                .bind(index as i64 + 1)
                .bind(id)
                .bind(path)
                .execute(self.pool())
                .await?;
        }
        sqlx::query("UPDATE albums SET sort = 'manual' WHERE id = $1").bind(id).execute(self.pool()).await?;
        Ok(())
    }

    /// Whether a media path belongs to an album (smart albums: whether it matches the saved search).
    pub async fn album_contains(&self, id: i64, path: &str) -> Result<bool> {
        let Some(album) = self.album(id).await? else { return Ok(false) };
        let count: i64 = if album.kind == "smart" {
            let mut filter = smart_filter(album.rules.as_ref().unwrap_or(&SmartRules::default()), 1);
            filter.add("m.path = ?", path.to_string());
            let sql = format!("SELECT COUNT(*) FROM media m{}", filter.sql);
            let row: sqlx::any::AnyRow =
                sqlx::query_with(sqlx::AssertSqlSafe(sql), filter.arguments).fetch_one(self.pool()).await?;
            row.try_get(0)?
        } else {
            sqlx::query("SELECT COUNT(*) FROM album_items WHERE album_id = $1 AND path = $2")
                .bind(id)
                .bind(path)
                .fetch_one(self.pool())
                .await?
                .try_get(0)?
        };
        Ok(count > 0)
    }

    // ------------------------------------------------------------------ passwords

    /// An album's password hash, when it has one.
    pub async fn album_password(&self, id: i64) -> Result<Option<String>> {
        Ok(sqlx::query("SELECT password_hash FROM albums WHERE id = $1")
            .bind(id)
            .fetch_optional(self.pool())
            .await?
            .map(|row| row.try_get::<Option<String>, _>(0))
            .transpose()?
            .flatten())
    }

    /// Protects an album (`Some` hash) or removes its protection (`None`).
    pub async fn set_album_password(&self, id: i64, hash: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE albums SET password_hash = $1 WHERE id = $2").bind(hash).bind(id).execute(self.pool()).await?;
        Ok(())
    }

    /// Albums protected by a password.
    pub async fn locked_albums(&self) -> Result<Vec<i64>> {
        let rows = sqlx::query("SELECT id FROM albums WHERE password_hash IS NOT NULL ORDER BY id").fetch_all(self.pool()).await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    /// The photos of these albums.
    pub async fn photos_of_albums(&self, ids: &[i64]) -> Result<std::collections::HashSet<String>> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let list: Vec<String> = ids.iter().map(i64::to_string).collect();
        // Safe: the list is made of integers only.
        let sql = format!("SELECT DISTINCT path FROM album_items WHERE album_id IN ({})", list.join(", "));
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(self.pool()).await?;
        Ok(rows.iter().map(|r| r.try_get(0)).collect::<Result<_, _>>()?)
    }

    // ------------------------------------------------------------------ share links

    pub async fn create_share(&self, token_hash: &str, album_id: i64, created_by: i64, created: &str, expires: &str,
                              password_hash: Option<&str>) -> Result<i64> {
        if self.album_row(album_id).await?.is_none() {
            bail!("unknown album");
        }
        Ok(sqlx::query("INSERT INTO shares(token_hash, album_id, created_by, created, expires, password_hash)
                        VALUES($1, $2, $3, $4, $5, $6) RETURNING id")
            .bind(token_hash)
            .bind(album_id)
            .bind(created_by)
            .bind(created)
            .bind(expires)
            .bind(password_hash)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?)
    }

    pub async fn shares(&self, album_id: i64) -> Result<Vec<ShareRecord>> {
        Ok(sqlx::query_as::<_, ShareRecord>(
            "SELECT id, album_id, expires, password_hash, revoked FROM shares WHERE album_id = $1 ORDER BY id")
            .bind(album_id)
            .fetch_all(self.pool())
            .await?)
    }

    pub async fn revoke_share(&self, id: i64, at: &str) -> Result<bool> {
        let done = sqlx::query("UPDATE shares SET revoked = $1 WHERE id = $2 AND revoked IS NULL")
            .bind(at)
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// A live share link: not expired, not revoked.
    pub async fn share(&self, token_hash: &str, now: &str) -> Result<Option<ShareRecord>> {
        Ok(sqlx::query_as::<_, ShareRecord>(
            "SELECT id, album_id, expires, password_hash, revoked FROM shares
             WHERE token_hash = $1 AND expires > $2 AND revoked IS NULL")
            .bind(token_hash)
            .bind(now)
            .fetch_optional(self.pool())
            .await?)
    }
}
