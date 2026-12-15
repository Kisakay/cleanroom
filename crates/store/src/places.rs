//! Where photos were taken: their GPS coordinates, for the map.

use anyhow::Result;
use cleanroom_api::{MediaItem, MediaPage, MAX_PAGE};
use sqlx::Row;

use crate::{MediaRow, Store};

const MEDIA_COLUMNS: &str =
    "m.path, m.kind, m.size, m.date, m.camera, m.width, m.height, m.lat, m.lon, m.favorite, m.rating, m.tags, m.caption";

/// A photo with coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Located {
    pub path: String,
    pub lat: f64,
    pub lon: f64,
    pub date: Option<String>,
}

/// A latitude and longitude box; south and west are included, north and east are not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

/// `AND m.path NOT IN (...)` for the photos of these (locked) albums; built from integers only.
fn hiding(hidden_albums: &[i64]) -> String {
    if hidden_albums.is_empty() {
        return String::new();
    }
    let ids: Vec<String> = hidden_albums.iter().map(i64::to_string).collect();
    format!(" AND m.path NOT IN (SELECT path FROM album_items WHERE album_id IN ({}))", ids.join(", "))
}

impl Store {
    /// Every photo with valid coordinates, except those of these (locked) albums.
    pub async fn located(&self, hidden_albums: &[i64]) -> Result<Vec<Located>> {
        // Safe: built from constants and integer album ids only.
        let sql = format!(
            "SELECT m.path, m.lat, m.lon, m.date FROM media m
             WHERE m.lat IS NOT NULL AND m.lon IS NOT NULL{}
             ORDER BY m.date, m.path",
            hiding(hidden_albums)
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(self.pool()).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let (lat, lon): (f64, f64) = (row.try_get(1)?, row.try_get(2)?);
            // (0, 0) is what some cameras write when they have no fix.
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) || (lat == 0.0 && lon == 0.0) {
                continue;
            }
            out.push(Located { path: row.try_get(0)?, lat, lon, date: row.try_get(3)? });
        }
        Ok(out)
    }

    /// Photos taken inside an area, newest first.
    pub async fn photos_in(&self, area: Area, offset: i64, limit: i64, hidden_albums: &[i64]) -> Result<MediaPage> {
        let (limit, offset) = (limit.clamp(1, MAX_PAGE), offset.max(0));
        let filter = format!(
            "m.lat IS NOT NULL AND m.lon IS NOT NULL AND m.lat >= $1 AND m.lat < $2 AND m.lon >= $3 AND m.lon < $4
             AND NOT (m.lat = 0 AND m.lon = 0){}",
            hiding(hidden_albums)
        );
        // Safe: built from constants and integer album ids; the coordinates are bound.
        let total: i64 = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM media m WHERE {filter}")))
            .bind(area.south)
            .bind(area.north)
            .bind(area.west)
            .bind(area.east)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?;
        let sql = format!("SELECT {MEDIA_COLUMNS} FROM media m WHERE {filter}
                           ORDER BY m.date DESC NULLS LAST, m.path LIMIT $5 OFFSET $6");
        let rows = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql))
            .bind(area.south)
            .bind(area.north)
            .bind(area.west)
            .bind(area.east)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await?;
        Ok(MediaPage { items: rows.into_iter().map(MediaItem::from).collect(), total, offset })
    }
}
