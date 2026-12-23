//! Asynchronous access to a Cleanroom catalogue, on SQLite or PostgreSQL.
//!
//! The backend is chosen by the connection URL (`sqlite://…` or `postgres://…`). Queries are written once in SQL
//! that both databases accept: `$1` placeholders, `COUNT(*) FILTER`, `NULLS LAST`, and casts to `BIGINT` where
//! PostgreSQL would otherwise widen an aggregate to `numeric`. Each backend has its own migrations
//! (`migrations/sqlite`, `migrations/postgres`); version 1 is the Cleanroom 3.0 schema.

pub mod albums;
pub mod auth;
pub mod embeddings;
pub mod events;
pub mod people;
pub mod ocr;
pub mod places;
pub mod rules;

use std::path::Path;
use std::str::FromStr;

use anyhow::{anyhow, Context, Result};
use cleanroom_api::{
    Job, JobKind, JobRequest, JobState, LibraryStats, MediaItem, MediaPage, MediaQuery, Sort, DEFAULT_PAGE, MAX_PAGE,
};
use sqlx::any::AnyPoolOptions;
use sqlx::migrate::Migrator;
use sqlx::{AnyPool, Executor, FromRow, Row};

static SQLITE_MIGRATIONS: Migrator = sqlx::migrate!("./migrations/sqlite");
static POSTGRES_MIGRATIONS: Migrator = sqlx::migrate!("./migrations/postgres");

/// Database behind a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Sqlite => "sqlite",
            Backend::Postgres => "postgres",
        }
    }
}

impl FromStr for Backend {
    type Err = anyhow::Error;

    /// Backend of a connection URL.
    fn from_str(url: &str) -> Result<Self> {
        if url.starts_with("sqlite:") {
            Ok(Backend::Sqlite)
        } else if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            Ok(Backend::Postgres)
        } else {
            Err(anyhow!("Unsupported database URL (expected sqlite:// or postgres://)"))
        }
    }
}

/// A connection pool to one catalogue.
#[derive(Clone, Debug)]
pub struct Store {
    pool: AnyPool,
    backend: Backend,
}

/// URL of the SQLite catalogue kept inside a library.
pub fn library_url(library: &Path) -> String {
    format!("sqlite://{}?mode=rwc", library.join(".cleanroom").join("catalogue.sqlite").display())
}

impl Store {
    /// Connects to a catalogue. Does not change its schema: call `migrate` for that.
    pub async fn connect(url: &str) -> Result<Self> {
        sqlx::any::install_default_drivers();
        let backend: Backend = url.parse()?;
        let pool = AnyPoolOptions::new()
            .max_connections(if backend == Backend::Sqlite { 4 } else { 16 })
            .after_connect(move |connection, _| {
                Box::pin(async move {
                    if backend == Backend::Sqlite {
                        // Same settings as the engine: WAL, and wait instead of failing while it writes.
                        connection.execute("PRAGMA journal_mode = WAL").await?;
                        connection.execute("PRAGMA synchronous = NORMAL").await?;
                        connection.execute("PRAGMA busy_timeout = 30000").await?;
                        connection.execute("PRAGMA foreign_keys = ON").await?;
                    }
                    Ok(())
                })
            })
            .connect(url)
            .await
            .with_context(|| format!("connecting to the {} catalogue", backend.as_str()))?;
        Ok(Self { pool, backend })
    }

    /// Connects to the SQLite catalogue of a library.
    pub async fn open_library(library: &Path) -> Result<Self> {
        Self::connect(&library_url(library)).await
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Deletes sessions expired before `now` and audit entries older than `audit_before` (ISO-8601 UTC).
    /// Returns how many of each went.
    pub async fn purge_expired(&self, now: &str, audit_before: &str) -> Result<(u64, u64)> {
        let sessions = sqlx::query("DELETE FROM sessions WHERE expires <= $1").bind(now).execute(self.pool()).await?;
        let audit = sqlx::query("DELETE FROM audit WHERE at < $1").bind(audit_before).execute(self.pool()).await?;
        Ok((sessions.rows_affected(), audit.rows_affected()))
    }

    /// A consistent copy of a SQLite catalogue at `target` (which must not exist), taken while it is in use.
    /// PostgreSQL has its own tools (pg_dump): nothing is done there.
    pub async fn snapshot(&self, target: &Path) -> Result<bool> {
        if self.backend != Backend::Sqlite {
            return Ok(false);
        }
        sqlx::query("VACUUM INTO $1")
            .bind(target.display().to_string())
            .execute(self.pool())
            .await
            .with_context(|| format!("copying the catalogue to {}", target.display()))?;
        Ok(true)
    }

    /// SQLite's quick integrity check: `ok`, or what it found wrong. Always `ok` on PostgreSQL.
    pub async fn quick_check(&self) -> Result<String> {
        if self.backend != Backend::Sqlite {
            return Ok("ok".into());
        }
        let rows = sqlx::query("PRAGMA quick_check").fetch_all(self.pool()).await?;
        let found: Vec<String> = rows.iter().filter_map(|row| row.try_get::<String, _>(0).ok()).collect();
        Ok(if found.is_empty() { "ok".into() } else { found.join("; ") })
    }

    /// Applies the pending migrations of this backend.
    pub async fn migrate(&self) -> Result<()> {
        let migrator = match self.backend {
            Backend::Sqlite => &SQLITE_MIGRATIONS,
            Backend::Postgres => &POSTGRES_MIGRATIONS,
        };
        migrator.run(&self.pool).await.context("migrating the catalogue")?;
        Ok(())
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    // ------------------------------------------------------------------ settings

    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = $1").bind(key).fetch_optional(&self.pool).await?;
        Ok(row.map(|r| r.try_get::<Option<String>, _>(0)).transpose()?.flatten())
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query("INSERT INTO settings(key, value) VALUES($1, $2) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------------ gallery

    /// Summary counters of the library.
    /// Bytes and file counts by kind, year and camera.
    pub async fn storage(&self) -> Result<cleanroom_api::Storage> {
        macro_rules! lines {
            ($label:expr, $order:expr, $limit:expr) => {
                sqlx::query(concat!("SELECT ", $label, ", COUNT(*), CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM media GROUP BY 1 ORDER BY ",
                                    $order, $limit))
            };
        }
        let collect = |rows: Vec<sqlx::any::AnyRow>| -> Result<Vec<cleanroom_api::StorageLine>> {
            rows.iter()
                .map(|r| Ok(cleanroom_api::StorageLine { label: r.try_get(0)?, count: r.try_get(1)?, bytes: r.try_get(2)? }))
                .collect()
        };
        Ok(cleanroom_api::Storage {
            by_kind: collect(lines!("kind", "3 DESC", "").fetch_all(&self.pool).await?)?,
            by_year: collect(lines!("COALESCE(SUBSTR(date, 1, 4), 'unknown')", "1 DESC", "").fetch_all(&self.pool).await?)?,
            by_camera: collect(lines!("COALESCE(camera, 'unknown')", "3 DESC, 1", " LIMIT 12").fetch_all(&self.pool).await?)?,
        })
    }

    pub async fn stats(&self) -> Result<LibraryStats> {
        let row = sqlx::query(
            "SELECT COUNT(*),
                    COUNT(*) FILTER (WHERE kind = 'image'),
                    COUNT(*) FILTER (WHERE kind = 'video'),
                    COUNT(*) FILTER (WHERE favorite <> 0),
                    COUNT(*) FILTER (WHERE date IS NULL),
                    CAST(COALESCE(SUM(size), 0) AS BIGINT)
             FROM media",
        )
        .fetch_one(&self.pool)
        .await?;
        let albums: i64 = sqlx::query("SELECT COUNT(*) FROM albums").fetch_one(&self.pool).await?.try_get(0)?;
        let pending: i64 = sqlx::query("SELECT COUNT(*) FROM pairs WHERE status = 'pending'")
            .fetch_one(&self.pool)
            .await?
            .try_get(0)?;
        Ok(LibraryStats {
            media: row.try_get(0)?,
            images: row.try_get(1)?,
            videos: row.try_get(2)?,
            favorites: row.try_get(3)?,
            undated: row.try_get(4)?,
            bytes: row.try_get(5)?,
            albums,
            pending_review: pending,
        })
    }

    /// Whether a file with this SHA-256 (lowercase hex) was imported (`Some(true)`), was rejected (`Some(false)`),
    /// or is unknown (`None`).
    pub async fn file_known(&self, sha: &str) -> Result<Option<bool>> {
        let known = sqlx::query("SELECT 1 FROM known WHERE sha = $1").bind(sha).fetch_optional(&self.pool).await?;
        if known.is_some() {
            return Ok(Some(true));
        }
        let rejected = sqlx::query("SELECT 1 FROM rejected WHERE sha = $1").bind(sha).fetch_optional(&self.pool).await?;
        Ok(rejected.map(|_| false))
    }

    /// One page of the gallery.
    pub async fn media_page(&self, query: &MediaQuery) -> Result<MediaPage> {
        self.media_page_hiding(query, &[]).await
    }

    /// One page of the gallery without the photos of these (locked) albums.
    pub async fn media_page_hiding(&self, query: &MediaQuery, hidden_albums: &[i64]) -> Result<MediaPage> {
        let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
        let offset = query.offset.max(0);
        let mut conditions = Vec::new();
        if query.kind.is_some() {
            conditions.push("kind = $1".to_string());
        }
        if query.favorite == Some(true) {
            conditions.push("favorite <> 0".to_string());
        }
        if !hidden_albums.is_empty() {
            let ids: Vec<String> = hidden_albums.iter().map(i64::to_string).collect();
            conditions.push(format!("path NOT IN (SELECT path FROM album_items WHERE album_id IN ({}))", ids.join(", ")));
        }
        let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
        let next = if query.kind.is_some() { 2 } else { 1 };
        let order = match query.sort {
            Sort::NewestFirst => "date DESC NULLS LAST, path",
            Sort::OldestFirst => "date ASC NULLS LAST, path",
        };
        let sql = format!(
            "SELECT path, kind, size, date, camera, width, height, lat, lon, favorite, rating, tags, caption
             FROM media{filter} ORDER BY {order} LIMIT ${next} OFFSET ${}",
            next + 1
        );
        let count_sql = format!("SELECT COUNT(*) FROM media{filter}");
        // Safe: both strings are assembled only from the constant fragments above and integer album ids; every value
        // from the request (kind, limit, offset) is a bound parameter.
        let mut items = sqlx::query_as::<_, MediaRow>(sqlx::AssertSqlSafe(sql));
        let mut count = sqlx::query(sqlx::AssertSqlSafe(count_sql));
        if let Some(kind) = query.kind {
            items = items.bind(kind.as_str());
            count = count.bind(kind.as_str());
        }
        let rows = items.bind(limit).bind(offset).fetch_all(&self.pool).await?;
        let total: i64 = count.fetch_one(&self.pool).await?.try_get(0)?;
        Ok(MediaPage { items: rows.into_iter().map(MediaItem::from).collect(), total, offset })
    }
}

/// Columns of a job, as a literal so that queries built from it stay compile-time constants.
macro_rules! job_select {
    () => {
        "SELECT id, kind, source, sensitivity, priority, state, created, started, finished, error, report FROM jobs"
    };
}

impl Store {
    // ------------------------------------------------------------------ jobs

    /// Records a new queued job and returns it.
    pub async fn create_job(&self, request: &JobRequest, created: &str) -> Result<Job> {
        let id: i64 = sqlx::query(
            "INSERT INTO jobs(kind, source, sensitivity, priority, state, created) VALUES($1, $2, $3, $4, $5, $6)
             RETURNING id",
        )
        .bind(request.kind.as_str())
        .bind(request.source.as_deref())
        .bind(request.sensitivity.as_deref())
        .bind(request.priority)
        .bind(JobState::Queued.as_str())
        .bind(created)
        .fetch_one(&self.pool)
        .await?
        .try_get(0)?;
        self.job(id).await?.ok_or_else(|| anyhow!("job {id} vanished"))
    }

    pub async fn job(&self, id: i64) -> Result<Option<Job>> {
        let row = sqlx::query_as::<_, JobRow>(concat!(job_select!(), " WHERE id = $1"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(Job::try_from).transpose()
    }

    /// Most recent jobs first.
    pub async fn jobs(&self, limit: i64) -> Result<Vec<Job>> {
        let rows = sqlx::query_as::<_, JobRow>(concat!(job_select!(), " ORDER BY id DESC LIMIT $1"))
            .bind(limit.clamp(1, 1000))
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(Job::try_from).collect()
    }

    /// Saves the state of a job. `started` and `finished` are kept when not given.
    pub async fn update_job(&self, id: i64, state: JobState, started: Option<&str>, finished: Option<&str>,
                            error: Option<&str>, report: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET state = $1, started = COALESCE($2, started), finished = COALESCE($3, finished),
                             error = COALESCE($4, error), report = COALESCE($5, report)
             WHERE id = $6",
        )
        .bind(state.as_str())
        .bind(started)
        .bind(finished)
        .bind(error)
        .bind(report)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// At start-up: jobs left queued, running or paused by a previous run are marked interrupted.
    pub async fn interrupt_unfinished_jobs(&self, now: &str) -> Result<u64> {
        let done = sqlx::query(
            "UPDATE jobs SET state = 'interrupted', finished = $1 WHERE state IN ('queued', 'running', 'paused')",
        )
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}


#[derive(FromRow)]
struct JobRow {
    id: i64,
    kind: String,
    source: Option<String>,
    sensitivity: Option<String>,
    priority: i64,
    state: String,
    created: String,
    started: Option<String>,
    finished: Option<String>,
    error: Option<String>,
    report: Option<String>,
}

impl TryFrom<JobRow> for Job {
    type Error = anyhow::Error;

    fn try_from(row: JobRow) -> Result<Self> {
        Ok(Job {
            id: row.id,
            kind: JobKind::parse(&row.kind).ok_or_else(|| anyhow!("unknown job kind {}", row.kind))?,
            source: row.source,
            sensitivity: row.sensitivity,
            priority: row.priority,
            state: JobState::parse(&row.state).ok_or_else(|| anyhow!("unknown job state {}", row.state))?,
            progress: None,
            created: row.created,
            started: row.started,
            finished: row.finished,
            error: row.error,
            report: row.report,
        })
    }
}

/// Row of the media table, as both databases return it.
#[derive(FromRow)]
pub(crate) struct MediaRow {
    path: String,
    kind: Option<String>,
    size: Option<i64>,
    date: Option<String>,
    camera: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
    lat: Option<f64>,
    lon: Option<f64>,
    favorite: i64,
    rating: Option<i64>,
    tags: Option<String>,
    caption: Option<String>,
}

impl From<MediaRow> for MediaItem {
    fn from(row: MediaRow) -> Self {
        MediaItem {
            path: row.path,
            kind: row.kind,
            size: row.size,
            date: row.date,
            camera: row.camera,
            width: row.width,
            height: row.height,
            lat: row.lat,
            lon: row.lon,
            favorite: row.favorite != 0,
            rating: row.rating,
            tags: row.tags,
            caption: row.caption,
        }
    }
}

