//! Gallery index: dates, cameras, GPS, favorites, albums, ratings, map, devices, export, merging.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, LazyLock};

use anyhow::{anyhow, Result};
use chrono::{Datelike, Duration, Local, NaiveDateTime};
use image::GrayImage;
use regex::Regex;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

use super::imaging;
use super::media::{self, capture_date, iter_media, Extensions, SidecarFinder};
use super::sorter::{self, PhotoSorter, Report, SorterOptions};
use super::util::{self, file_name, join_posix, relative_posix, Callback, Flag, DECODE_SLOTS};

pub const MEDIA_COLUMNS: &[&str] = &[
    "path", "kind", "date", "taken", "camera", "lat", "lon", "width", "height", "favorite", "size", "sharpness",
    "screenshot", "added", "rating", "tags", "caption",
];
/// Laplacian variance (image reduced to 512 px) below which a photo counts as blurry.
pub const BLUR_THRESHOLD: f64 = 20.0;

const MONTH_NAMES: &[(&str, u32)] = &[
    ("january", 1), ("jan", 1), ("february", 2), ("feb", 2), ("march", 3), ("mar", 3), ("april", 4), ("apr", 4),
    ("may", 5), ("june", 6), ("jun", 6), ("july", 7), ("jul", 7), ("august", 8), ("aug", 8), ("september", 9),
    ("sep", 9), ("sept", 9), ("october", 10), ("oct", 10), ("november", 11), ("nov", 11), ("december", 12),
    ("dec", 12),
];

/// "2023", "2023-05", "05/2023", "may 2023", "14 may 2023", "may 14, 2023", "14/05/2023" -> date prefix.
/// Numeric dates are read day first (DD/MM/YYYY).
pub fn date_query(text: &str) -> Option<String> {
    let text = text.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"^((?:19|20)\d{2})$",
            r"^((?:19|20)\d{2})-(\d{1,2})$",
            r"^(\d{1,2})/((?:19|20)\d{2})$",
            r"^((?:19|20)\d{2})-(\d{1,2})-(\d{1,2})$",
            r"^(\d{1,2})/(\d{1,2})/((?:19|20)\d{2})$",
        ]
        .iter()
        .map(|p| Regex::new(p).unwrap())
        .collect()
    });
    let n = |s: &str| s.parse::<u32>().unwrap_or(0);
    for (index, pattern) in PATTERNS.iter().enumerate() {
        if let Some(m) = pattern.captures(&text) {
            let value = match index {
                0 => m[1].to_string(),
                1 => format!("{}-{:02}", &m[1], n(&m[2])),
                2 => format!("{}-{:02}", &m[2], n(&m[1])),
                3 => format!("{}-{:02}-{:02}", &m[1], n(&m[2]), n(&m[3])),
                _ => format!("{}-{:02}-{:02}", &m[3], n(&m[2]), n(&m[1])),
            };
            let month = if value.len() >= 7 { n(&value[5..7]) } else { 1 };
            return (1..=12).contains(&month).then_some(value);
        }
    }
    // "14 may 2023", "may 2023", "may 14 2023" or "may 14, 2023" (an optional dot after an abbreviation).
    static NAMED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(\d{1,2}) )?([a-z]+)\.?(?: (\d{1,2}))?,? ((?:19|20)\d{2})$").unwrap()
    });
    let m = NAMED.captures(&text)?;
    if m.get(1).is_some() && m.get(3).is_some() {
        return None;
    }
    let month = MONTH_NAMES.iter().find(|(name, _)| *name == &m[2])?.1;
    let value = format!("{}-{month:02}", &m[4]);
    Some(match m.get(1).or(m.get(3)) {
        Some(day) => format!("{value}-{:02}", n(day.as_str())),
        None => value,
    })
}

pub fn normalize_tags<S: AsRef<str>>(tags: &[S]) -> Vec<String> {
    let mut set: Vec<String> = tags
        .iter()
        .flat_map(|t| t.as_ref().split([',', ';']).map(str::to_string).collect::<Vec<_>>())
        .map(|t| t.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !t.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    set.sort();
    set
}

static SCREENSHOT_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)screenshot|screen[ _-]?shot|capture[ _-]d.?[ée]cran|bildschirmfoto|captura|scrn").unwrap()
});

fn stddev(gray: &GrayImage) -> f64 {
    let data = gray.as_raw();
    if data.is_empty() {
        return 0.0;
    }
    let mean = data.iter().map(|v| f64::from(*v)).sum::<f64>() / data.len() as f64;
    (data.iter().map(|v| (f64::from(*v) - mean).powi(2)).sum::<f64>() / data.len() as f64).sqrt()
}

/// Sharpness: Laplacian variance; None for images too flat to judge.
pub fn sharpness(path: &Path) -> Option<f64> {
    let gray = {
        let _slot = DECODE_SLOTS.acquire();
        let image = imaging::decode(path, Some((1024, 1024))).ok()?;
        imaging::box_thumbnail(&imaging::to_gray(&image), 512, 512)
    };
    if stddev(&gray) < 12.0 {
        return None;
    }
    let (w, h) = (gray.width() as usize, gray.height() as usize);
    let src = gray.as_raw();
    // Kernel [0 1 0 / 1 -4 1 / 0 1 0] offset by 128 and clamped to 0-255; edges are copied over (Pillow).
    let mut out: Vec<u8> = src.clone();
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let at = y * w + x;
            let value = i32::from(src[at - w]) + i32::from(src[at + w]) + i32::from(src[at - 1])
                + i32::from(src[at + 1]) - 4 * i32::from(src[at]) + 128;
            out[at] = value.clamp(0, 255) as u8;
        }
    }
    let mean = out.iter().map(|v| f64::from(*v)).sum::<f64>() / out.len() as f64;
    let variance = out.iter().map(|v| (f64::from(*v) - mean).powi(2)).sum::<f64>() / out.len() as f64;
    Some((variance * 10.0).round() / 10.0)
}

pub fn is_screenshot(path: &Path, camera: Option<&str>, taken: Option<&str>) -> bool {
    if SCREENSHOT_NAME.is_match(&file_name(path)) {
        return true;
    }
    util::suffix_lower(path) == ".png" && camera.is_none() && taken.is_none()
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct MediaItem {
    pub path: String,
    pub kind: Option<String>,
    pub date: Option<String>,
    pub taken: Option<String>,
    pub camera: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub favorite: i64,
    pub size: Option<i64>,
    pub sharpness: Option<f64>,
    pub screenshot: Option<i64>,
    pub added: Option<String>,
    pub rating: Option<i64>,
    pub tags: Option<String>,
    pub caption: Option<String>,
}

impl MediaItem {
    fn from_row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            path: r.get(0)?, kind: r.get(1)?, date: r.get(2)?, taken: r.get(3)?, camera: r.get(4)?, lat: r.get(5)?,
            lon: r.get(6)?, width: r.get(7)?, height: r.get(8)?, favorite: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
            size: r.get(10)?, sharpness: r.get(11)?, screenshot: r.get(12)?, added: r.get(13)?, rating: r.get(14)?,
            tags: r.get(15)?, caption: r.get(16)?,
        })
    }

    pub fn is_video(&self) -> bool {
        self.kind.as_deref() == Some("video")
    }

    pub fn tag_list(&self) -> Vec<String> {
        self.tags.as_deref().unwrap_or("").split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()
    }

    fn csv_value(&self, column: &str) -> String {
        let text = |v: &Option<String>| v.clone().unwrap_or_default();
        let int = |v: &Option<i64>| v.map(|v| v.to_string()).unwrap_or_default();
        let float = |v: &Option<f64>| v.map(|v| v.to_string()).unwrap_or_default();
        match column {
            "path" => self.path.clone(),
            "kind" => text(&self.kind),
            "date" => text(&self.date),
            "taken" => text(&self.taken),
            "camera" => text(&self.camera),
            "lat" => float(&self.lat),
            "lon" => float(&self.lon),
            "width" => int(&self.width),
            "height" => int(&self.height),
            "favorite" => self.favorite.to_string(),
            "size" => int(&self.size),
            "sharpness" => float(&self.sharpness),
            "screenshot" => int(&self.screenshot),
            "added" => text(&self.added),
            "rating" => int(&self.rating),
            "tags" => text(&self.tags),
            _ => text(&self.caption),
        }
    }
}

/// Gallery filters (Catalog.query).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub text: String,
    pub kind: Option<String>,
    pub camera: Option<String>,
    pub favorites: bool,
    pub album: Option<i64>,
    pub gps: bool,
    /// "2024", "2024-07" or "unknown"
    pub period: Option<String>,
    pub blurry: bool,
    pub screenshots: bool,
    pub big: bool,
    pub memories: bool,
    pub recent: bool,
    pub oldest_first: bool,
    pub min_rating: i64,
    pub tag: Option<String>,
    pub bursts: bool,
    pub small: bool,
    pub unreadable: bool,
    pub undated: bool,
    /// Only these media paths, in this order (a search by content, best match first); the other filters still
    /// apply.
    pub ranked: Option<Vec<String>>,
    /// Words the text read in the photo must all contain (`ocr:"word"` in a search, read by the server).
    pub ocr: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Statistics {
    pub total: i64,
    pub photos: i64,
    pub videos: i64,
    pub bytes: i64,
    pub favorites: i64,
    pub rated: i64,
    pub by_year: Vec<(String, i64)>,
    pub by_camera: Vec<(String, i64)>,
    pub by_month: Vec<(i64, i64)>,
    pub busiest_days: Vec<(String, i64)>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CollectionCounts {
    pub blurry: i64,
    pub screenshots: i64,
    pub memories: i64,
    pub recent: i64,
    pub small: i64,
    pub unreadable: i64,
    pub undated: i64,
    pub bursts: i64,
}

pub struct Catalog {
    pub library: PathBuf,
    pub db: Connection,
    flat: Option<HashSet<String>>,
}

impl Catalog {
    pub fn open(library: &Path) -> Result<Self> {
        let library = util::resolve(library);
        drop(PhotoSorter::open(&library)?); // creates or upgrades the schema
        let db = sorter::open_catalogue(&library.join(".cleanroom").join("catalogue.sqlite"))?;
        Ok(Self { library, db, flat: None })
    }

    // ------------------------------------------------------------------ indexing

    /// Updates the index from dedup; only new or modified files are read again.
    pub fn refresh(&mut self, progress: Option<&dyn Fn(usize, usize)>, workers: Option<usize>, cancel: Option<&Flag>)
                   -> Result<usize> {
        let dedup = self.library.join("dedup");
        let known: HashMap<String, Option<String>> = self
            .db
            .prepare("SELECT canonical, capture_date FROM known WHERE master=1")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let flat = self.flat_paths().clone();
        let indexed: HashMap<String, (i64, i64)> = self
            .db
            .prepare("SELECT path, size, mtime_ns, kind, sharpness FROM media")?
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?, r.get::<_, Option<f64>>(4)?))
            })?
            .filter_map(|r| r.ok())
            .filter(|(path, _, _, kind, sharp)| !(kind.as_deref() == Some("image") && sharp.is_none() && !flat.contains(path)))
            .map(|(path, size, mtime, _, _)| (path, (size.unwrap_or(-1), mtime.unwrap_or(-1))))
            .collect();
        let added: HashMap<String, Option<String>> = self
            .db
            .prepare("SELECT destination, MAX(imported_at) FROM imports WHERE status='copied' GROUP BY destination")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut present = HashSet::new();
        let mut changed: Vec<(PathBuf, String, util::Stat)> = Vec::new();
        for path in iter_media(&dedup, &[], Extensions::Media) {
            let relative = relative_posix(&path, &self.library).unwrap_or_default();
            present.insert(relative.clone());
            let Ok(stat) = util::stat(&path) else { continue };
            if indexed.get(&relative) != Some(&(stat.size as i64, stat.mtime_ns)) {
                changed.push((path, relative, stat));
            }
        }
        let sidecars = SidecarFinder::new();
        struct Row {
            relative: String,
            size: i64,
            mtime: i64,
            kind: &'static str,
            date: Option<String>,
            taken: Option<String>,
            camera: Option<String>,
            lat: Option<f64>,
            lon: Option<f64>,
            width: u32,
            height: u32,
            sharp: Option<f64>,
            screenshot: i64,
            added: Option<String>,
        }
        let analyse = |(path, relative, stat): &(PathBuf, String, util::Stat)| -> Row {
            let info = media::media_metadata(path); // the gallery needs no fingerprints: a single decode (sharpness)
            let date = known.get(relative).cloned().flatten().or_else(|| capture_date(path, &info, &sidecars).0);
            let video = info.kind == "video";
            Row {
                relative: relative.clone(),
                size: stat.size as i64,
                mtime: stat.mtime_ns,
                kind: if video { "video" } else { "image" },
                taken: info.taken.clone().or(date.clone()),
                date,
                camera: info.camera.clone(),
                lat: info.lat,
                lon: info.lon,
                width: info.width,
                height: info.height,
                sharp: if video { None } else { sharpness(path) },
                screenshot: if video { 0 } else { i64::from(is_screenshot(path, info.camera.as_deref(), info.taken.as_deref())) },
                added: added.get(relative).cloned().flatten(),
            }
        };
        // Few threads: the gallery is indexed in the background, without competing with a running import.
        let workers = workers.unwrap_or(2).max(1);
        let total = changed.len();
        let mut rows: Vec<Row> = Vec::with_capacity(total);
        let next = AtomicUsize::new(0);
        let stop = Flag::new();
        std::thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            for _ in 0..workers.min(total.max(1)) {
                let sender = sender.clone();
                let (next, stop, analyse, changed) = (&next, &stop, &analyse, &changed);
                scope.spawn(move || loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= changed.len() || stop.is_set() {
                        break;
                    }
                    if let Ok(row) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analyse(&changed[index]))) {
                        if sender.send(row).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(sender);
            for row in receiver {
                rows.push(row);
                if let Some(progress) = progress {
                    if rows.len().is_multiple_of(50) || rows.len() == total {
                        progress(rows.len(), total);
                    }
                }
                if cancel.is_some_and(Flag::is_set) {
                    stop.set();
                }
            }
        });
        util::release_memory();
        let transaction = self.db.unchecked_transaction()?;
        {
            let mut statement = transaction.prepare(
                "INSERT INTO media(path,size,mtime_ns,kind,date,taken,camera,lat,lon,width,height,sharpness,screenshot,added)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns,
                    kind=excluded.kind, date=excluded.date, taken=excluded.taken, camera=excluded.camera,
                    lat=excluded.lat, lon=excluded.lon, width=excluded.width, height=excluded.height,
                    sharpness=excluded.sharpness, screenshot=excluded.screenshot,
                    added=COALESCE(excluded.added, media.added)",
            )?;
            for row in &rows {
                statement.execute(params![row.relative, row.size, row.mtime, row.kind, row.date, row.taken, row.camera,
                                          row.lat, row.lon, row.width, row.height, row.sharp, row.screenshot, row.added])?;
            }
        }
        transaction.commit()?;
        let flat: Vec<String> = rows.iter().filter(|r| r.kind == "image" && r.sharp.is_none()).map(|r| r.relative.clone()).collect();
        self.mark_flat(flat)?;
        // Unreadable dedup (unplugged disk...): do not take it for an empty library, otherwise favorites,
        // ratings and albums would be erased.
        let unreadable = !dedup.is_dir() || (present.is_empty() && !indexed.is_empty());
        let gone: Vec<&String> = if unreadable {
            Vec::new()
        } else {
            indexed.keys().filter(|p| !present.contains(*p)).collect()
        };
        let transaction = self.db.unchecked_transaction()?;
        for path in &gone {
            transaction.execute("DELETE FROM media WHERE path=?", [path])?;
            transaction.execute("DELETE FROM album_items WHERE path=?", [path])?;
        }
        transaction.commit()?;
        Ok(rows.len() + gone.len())
    }

    fn flat_paths(&mut self) -> &HashSet<String> {
        if self.flat.is_none() {
            let raw: Option<String> = self
                .db
                .query_row("SELECT value FROM settings WHERE key='flat_images'", [], |r| r.get(0))
                .optional()
                .ok()
                .flatten();
            self.flat = Some(raw.and_then(|r| serde_json::from_str(&r).ok()).unwrap_or_default());
        }
        self.flat.as_ref().unwrap()
    }

    /// Images too flat to measure sharpness: no need to read them again every time.
    fn mark_flat(&mut self, paths: Vec<String>) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.flat_paths();
        let flat = self.flat.as_mut().unwrap();
        flat.extend(paths);
        let mut sorted: Vec<&String> = flat.iter().collect();
        sorted.sort();
        self.db.execute("INSERT OR REPLACE INTO settings VALUES('flat_images', ?)", [serde_json::to_string(&sorted)?])?;
        Ok(())
    }

    // ------------------------------------------------------------------ queries

    pub fn query(&self, q: &Query) -> Result<Vec<MediaItem>> {
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        use rusqlite::types::Value as V;
        if q.min_rating > 0 {
            clauses.push("IFNULL(m.rating,0) >= ?".into());
            values.push(V::Integer(q.min_rating));
        }
        if let Some(tag) = q.tag.as_deref().and_then(|t| normalize_tags(&[t]).into_iter().next()) {
            clauses.push("m.tags LIKE ?".into());
            values.push(V::Text(format!("%,{tag},%")));
        }
        if q.small {
            // Thumbnails, stickers, icons: judged by dimensions, not by file size.
            clauses.push("m.kind='image' AND IFNULL(m.width,0) > 0 AND max(m.width, m.height) < 640".into());
        }
        if q.unreadable {
            clauses.push("m.kind='image' AND IFNULL(m.width,0)=0".into());
        }
        if q.undated {
            clauses.push("m.date IS NULL".into());
        }
        if !q.ocr.is_empty() {
            // Text read by the server's OCR job: no table yet means no photo has been read.
            if !self.has_column("ocr_text", "text") {
                return Ok(Vec::new());
            }
            for term in &q.ocr {
                clauses.push("EXISTS (SELECT 1 FROM ocr_text o WHERE o.path = m.path AND lower(o.text) LIKE ? ESCAPE '\\')".into());
                let escaped = term.to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                values.push(V::Text(format!("%{escaped}%")));
            }
        }
        if let Some(ranked) = &q.ranked {
            if ranked.is_empty() {
                return Ok(Vec::new());
            }
            clauses.push(format!("m.path IN ({})", vec!["?"; ranked.len()].join(",")));
            values.extend(ranked.iter().map(|path| V::Text(path.clone())));
        }
        let mut order = if q.oldest_first {
            "m.date IS NULL, m.taken ASC, m.path ASC"
        } else {
            "m.date IS NULL, m.taken DESC, m.path DESC"
        };
        let mut limit = "";
        if q.blurry {
            clauses.push("m.sharpness IS NOT NULL AND m.sharpness < ? AND IFNULL(m.screenshot,0)=0".into());
            values.push(V::Real(BLUR_THRESHOLD));
        }
        if q.screenshots {
            clauses.push("m.screenshot=1".into());
        }
        if q.big {
            order = "m.size DESC";
            limit = "LIMIT 200";
        }
        if q.memories {
            let today = Local::now();
            clauses.push("substr(m.date,6,5)=? AND substr(m.date,1,4)<?".into());
            values.push(V::Text(today.format("%m-%d").to_string()));
            values.push(V::Text(today.year().to_string()));
        }
        if q.recent {
            clauses.push("m.added >= ?".into());
            values.push(V::Text((Local::now() - Duration::days(30)).format("%Y-%m-%dT%H:%M:%S").to_string()));
            order = "m.added DESC, m.taken DESC";
        }
        let when = if q.text.is_empty() { None } else { date_query(&q.text) };
        if let Some(when) = when {
            clauses.push("m.date LIKE ?".into());
            values.push(V::Text(format!("{when}%")));
        } else if !q.text.is_empty() {
            clauses.push("(m.path LIKE ? ESCAPE '\\' OR IFNULL(m.camera,'') LIKE ? ESCAPE '\\' \
                          OR IFNULL(m.tags,'') LIKE ? ESCAPE '\\' OR IFNULL(m.caption,'') LIKE ? ESCAPE '\\')".into());
            let pattern = format!("%{}%", q.text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            for _ in 0..4 {
                values.push(V::Text(pattern.clone()));
            }
        }
        if let Some(kind) = &q.kind {
            clauses.push("m.kind=?".into());
            values.push(V::Text(kind.clone()));
        }
        if let Some(camera) = &q.camera {
            clauses.push("m.camera=?".into());
            values.push(V::Text(camera.clone()));
        }
        if q.favorites {
            clauses.push("m.favorite=1".into());
        }
        if q.gps {
            clauses.push("m.lat IS NOT NULL".into());
        }
        match q.period.as_deref() {
            Some("unknown") => clauses.push("m.date IS NULL".into()),
            Some(period) => {
                clauses.push("m.date LIKE ?".into());
                values.push(V::Text(format!("{period}%")));
            }
            None => {}
        }
        let mut join = "";
        if let Some(album) = q.album {
            if let Some((smart, smart_values)) = self.smart_clauses(album) {
                clauses.extend(smart);
                values.extend(smart_values);
            } else {
                join = "JOIN album_items a ON a.path = m.path AND a.album_id = ?";
                values.insert(0, V::Integer(album));
            }
            // The album's own order, when it has one (set from the web dashboard or the API).
            if !q.big && !q.recent && self.has_column("albums", "sort") {
                let sort: Option<String> = self.db
                    .query_row("SELECT sort FROM albums WHERE id = ?", [album], |r| r.get(0))
                    .ok();
                order = match sort.as_deref() {
                    Some("date_desc") => "m.date IS NULL, m.taken DESC, m.path DESC",
                    Some("name") => "m.path ASC",
                    // The file name: the path without everything up to its last '/'.
                    Some("file_name") => "replace(m.path, rtrim(m.path, replace(m.path, '/', '')), ''), m.path",
                    Some("largest") => "m.size DESC, m.path",
                    Some("manual") if !join.is_empty() && self.has_column("album_items", "position") => {
                        "a.position IS NULL, a.position, m.date IS NULL, m.taken ASC, m.path ASC"
                    }
                    Some(_) => "m.date IS NULL, m.taken ASC, m.path ASC",
                    None => order,
                };
            }
        }
        let select = MEDIA_COLUMNS.iter().map(|c| format!("m.{c}")).collect::<Vec<_>>().join(", ");
        let filter = if clauses.is_empty() { String::new() } else { format!("WHERE {}", clauses.join(" AND ")) };
        let sql = format!("SELECT {select} FROM media m {join} {filter} ORDER BY {order} {limit}");
        let items: Vec<MediaItem> = self
            .db
            .prepare(&sql)?
            .query_map(params_from_iter(values.iter()), MediaItem::from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let mut items = if q.bursts { Self::bursts(items, 2.0) } else { items };
        if let Some(ranked) = &q.ranked {
            let rank: HashMap<&str, usize> = ranked.iter().enumerate().map(|(i, p)| (p.as_str(), i)).collect();
            items.sort_by_key(|item| rank.get(item.path.as_str()).copied().unwrap_or(usize::MAX));
        }
        Ok(items)
    }

    pub fn all(&self) -> Result<Vec<MediaItem>> {
        self.query(&Query::default())
    }

    /// Photos taken less than 2 s apart with the same camera (bursts).
    fn bursts(items: Vec<MediaItem>, gap: f64) -> Vec<MediaItem> {
        let mut timed: Vec<(NaiveDateTime, MediaItem)> = items
            .into_iter()
            .filter_map(|item| {
                let taken = item.taken.as_deref()?;
                let stamp = NaiveDateTime::parse_from_str(&taken[..taken.len().min(19)], "%Y-%m-%d %H:%M:%S").ok()?;
                Some((stamp, item))
            })
            .collect();
        timed.sort_by_key(|(stamp, _)| *stamp);
        let mut keep = HashSet::new();
        for pair in timed.windows(2) {
            let ((t1, a), (t2, b)) = (&pair[0], &pair[1]);
            if (*t2 - *t1).num_milliseconds() as f64 / 1000.0 <= gap && a.camera == b.camera {
                keep.insert(a.path.clone());
                keep.insert(b.path.clone());
            }
        }
        timed.into_iter().map(|(_, item)| item).filter(|item| keep.contains(&item.path)).collect()
    }

    /// [("2024", n), ("2024-07", n), ..., ("unknown", n)] from newest to oldest; "unknown" is the
    /// internal key for an unknown date.
    pub fn periods(&self) -> Result<Vec<(String, i64)>> {
        let months: Vec<(String, i64)> = self
            .db
            .prepare("SELECT substr(date,1,7), COUNT(*) FROM media WHERE date IS NOT NULL GROUP BY substr(date,1,7) ORDER BY 1 DESC")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut years: BTreeMap<String, i64> = BTreeMap::new();
        for (month, count) in &months {
            *years.entry(month.chars().take(4).collect()).or_default() += count;
        }
        let mut result = Vec::new();
        for (year, count) in years.iter().rev() {
            result.push((year.clone(), *count));
            result.extend(months.iter().filter(|(m, _)| m.starts_with(year.as_str()) && m.len() == 7).cloned());
        }
        let unknown: i64 = self.db.query_row("SELECT COUNT(*) FROM media WHERE date IS NULL", [], |r| r.get(0))?;
        if unknown > 0 {
            result.push(("unknown".into(), unknown));
        }
        Ok(result)
    }

    pub fn cameras(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT DISTINCT camera FROM media WHERE camera IS NOT NULL ORDER BY camera")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self.db.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
    }

    // ------------------------------------------------------------------ favorites and albums

    pub fn set_favorite(&self, path: &str, favorite: bool) -> Result<()> {
        self.db.execute("UPDATE media SET favorite=? WHERE path=?", params![i64::from(favorite), path])?;
        Ok(())
    }

    pub fn is_favorite(&self, path: &str) -> bool {
        self.db
            .query_row("SELECT favorite FROM media WHERE path=?", [path], |r| r.get::<_, Option<i64>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
            .is_some_and(|v| v != 0)
    }

    /// Whether a column exists: albums gained columns when a Cleanroom server first opened the catalogue (kind,
    /// rules, sort, cover...), and the desktop keeps working on catalogues without them.
    fn has_column(&self, table: &str, column: &str) -> bool {
        self.db
            .prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?"))
            .and_then(|mut statement| statement.exists([column]))
            .unwrap_or(false)
    }

    fn has_table(&self, table: &str) -> bool {
        self.db
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?", [table], |r| r.get::<_, i64>(0))
            .is_ok_and(|n| n > 0)
    }

    /// The saved search of a smart album, as WHERE clauses with their values; `None` for other albums.
    fn smart_clauses(&self, album: i64) -> Option<(Vec<String>, Vec<rusqlite::types::Value>)> {
        use rusqlite::types::Value as V;
        if !self.has_column("albums", "rules") {
            return None;
        }
        let (kind, rules): (String, Option<String>) = self
            .db
            .query_row("SELECT kind, rules FROM albums WHERE id = ?", [album], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()?;
        if kind != "smart" {
            return None;
        }
        let rules: serde_json::Value = rules.and_then(|r| serde_json::from_str(&r).ok()).unwrap_or_default();
        let (mut clauses, mut values) = (Vec::new(), Vec::new());
        if let Some(kind) = rules["kind"].as_str() {
            clauses.push("m.kind = ?".to_string());
            values.push(V::Text(kind.to_string()));
        }
        if let Some(rating) = rules["min_rating"].as_i64() {
            clauses.push("IFNULL(m.rating, 0) >= ?".to_string());
            values.push(V::Integer(rating));
        }
        match rules["favorite"].as_bool() {
            Some(true) => clauses.push("m.favorite <> 0".to_string()),
            Some(false) => clauses.push("m.favorite = 0".to_string()),
            None => {}
        }
        if let Some(camera) = rules["camera"].as_str() {
            clauses.push("m.camera = ?".to_string());
            values.push(V::Text(camera.to_string()));
        }
        if let Some(tag) = rules["tag"].as_str() {
            clauses.push("m.tags LIKE ?".to_string());
            values.push(V::Text(format!("%,{},%", tag.trim().to_lowercase())));
        }
        if let Some(period) = rules["period"].as_str() {
            clauses.push("m.date LIKE ?".to_string());
            values.push(V::Text(format!("{}%", period.trim())));
        }
        Some((clauses, values))
    }

    /// Albums photos can be added to (manual and event albums), by name, with their size.
    pub fn albums(&self) -> Result<Vec<(i64, String, i64)>> {
        let only_manual = if self.has_column("albums", "kind") { "WHERE a.kind <> 'smart'" } else { "" };
        Ok(self
            .db
            .prepare(&format!("SELECT a.id, a.name, COUNT(i.path) FROM albums a LEFT JOIN album_items i ON i.album_id = a.id
                               {only_manual} GROUP BY a.id ORDER BY a.name COLLATE NOCASE"))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Smart albums (saved searches, made from the web dashboard or the API), by name, with their current size.
    pub fn smart_albums(&self) -> Result<Vec<(i64, String, i64)>> {
        if !self.has_column("albums", "kind") {
            return Ok(Vec::new());
        }
        let albums: Vec<(i64, String)> = self
            .db
            .prepare("SELECT id, name FROM albums WHERE kind = 'smart' ORDER BY name COLLATE NOCASE")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        albums
            .into_iter()
            .map(|(id, name)| {
                let (clauses, values) = self.smart_clauses(id).unwrap_or_default();
                let filter = if clauses.is_empty() { String::new() } else { format!("WHERE {}", clauses.join(" AND ")) };
                let count = self.db.query_row(&format!("SELECT COUNT(*) FROM media m {filter}"),
                                              params_from_iter(values.iter()), |r| r.get(0))?;
                Ok((id, name, count))
            })
            .collect()
    }

    pub fn create_album(&self, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("Empty album name."));
        }
        self.db.execute("INSERT OR IGNORE INTO albums(name) VALUES(?)", [name])?;
        Ok(self.db.query_row("SELECT id FROM albums WHERE name=?", [name], |r| r.get(0))?)
    }

    pub fn rename_album(&self, album: i64, name: &str) -> Result<()> {
        self.db.execute("UPDATE albums SET name=? WHERE id=?", params![name.trim(), album])?;
        Ok(())
    }

    /// Deletes the album only: the photos stay in the library.
    pub fn delete_album(&self, album: i64) -> Result<()> {
        self.db.execute("DELETE FROM album_items WHERE album_id=?", [album])?;
        if self.has_table("shares") {
            self.db.execute("DELETE FROM shares WHERE album_id=?", [album])?;
        }
        if self.has_column("albums", "parent_id") {
            self.db.execute("UPDATE albums SET parent_id = NULL WHERE parent_id=?", [album])?;
        }
        self.db.execute("DELETE FROM albums WHERE id=?", [album])?;
        Ok(())
    }

    pub fn add_to_album<S: AsRef<str>>(&self, album: i64, paths: &[S]) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        for path in paths {
            transaction.execute("INSERT OR IGNORE INTO album_items(album_id, path) VALUES(?, ?)",
                                params![album, path.as_ref()])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn remove_from_album<S: AsRef<str>>(&self, album: i64, paths: &[S]) -> Result<()> {
        let transaction = self.db.unchecked_transaction()?;
        for path in paths {
            transaction.execute("DELETE FROM album_items WHERE album_id=? AND path=?", params![album, path.as_ref()])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn albums_of(&self, path: &str) -> Result<Vec<i64>> {
        Ok(self
            .db
            .prepare("SELECT album_id FROM album_items WHERE path=?")?
            .query_map([path], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn locations(&self) -> Result<Vec<MediaItem>> {
        self.query(&Query { gps: true, ..Query::default() })
    }

    pub fn collection_counts(&self) -> Result<CollectionCounts> {
        let today = Local::now();
        let month_day = today.format("%m-%d").to_string();
        let recent = (today - Duration::days(30)).format("%Y-%m-%dT%H:%M:%S").to_string();
        let (blurry, screenshots, memories, recent): (Option<i64>, Option<i64>, Option<i64>, Option<i64>) = self.db.query_row(
            "SELECT SUM(sharpness IS NOT NULL AND sharpness < ? AND IFNULL(screenshot,0)=0), SUM(screenshot=1),
                    SUM(substr(date,6,5)=? AND substr(date,1,4)<?), SUM(added >= ?) FROM media",
            params![BLUR_THRESHOLD, month_day, today.year().to_string(), recent],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let (small, unreadable, undated): (Option<i64>, Option<i64>, Option<i64>) = self.db.query_row(
            "SELECT SUM(kind='image' AND IFNULL(width,0) > 0 AND max(width, height) < 640),
                    SUM(kind='image' AND IFNULL(width,0)=0), SUM(date IS NULL) FROM media",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(CollectionCounts {
            blurry: blurry.unwrap_or(0),
            screenshots: screenshots.unwrap_or(0),
            memories: memories.unwrap_or(0),
            recent: recent.unwrap_or(0),
            small: small.unwrap_or(0),
            unreadable: unreadable.unwrap_or(0),
            undated: undated.unwrap_or(0),
            bursts: self.query(&Query { bursts: true, ..Query::default() })?.len() as i64,
        })
    }

    // ------------------------------------------------------------------ ratings, tags, captions

    pub fn set_rating<S: AsRef<str>>(&self, paths: &[S], rating: i64) -> Result<()> {
        let rating = rating.clamp(0, 5);
        let transaction = self.db.unchecked_transaction()?;
        for path in paths {
            transaction.execute("UPDATE media SET rating=? WHERE path=?",
                                params![(rating > 0).then_some(rating), path.as_ref()])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn tags_of(&self, path: &str) -> Vec<String> {
        let tags: Option<String> = self
            .db
            .query_row("SELECT tags FROM media WHERE path=?", [path], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
            .flatten();
        tags.unwrap_or_default().split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()
    }

    pub fn set_tags<S: AsRef<str>>(&self, path: &str, tags: &[S]) -> Result<()> {
        let tags = normalize_tags(tags);
        let value = (!tags.is_empty()).then(|| format!(",{},", tags.join(",")));
        self.db.execute("UPDATE media SET tags=? WHERE path=?", params![value, path])?;
        Ok(())
    }

    pub fn add_tags<S: AsRef<str>, T: AsRef<str>>(&self, paths: &[S], tags: &[T]) -> Result<()> {
        let extra = normalize_tags(tags);
        for path in paths {
            let mut current = self.tags_of(path.as_ref());
            current.extend(extra.iter().cloned());
            self.set_tags(path.as_ref(), &current)?;
        }
        Ok(())
    }

    pub fn remove_tags<S: AsRef<str>, T: AsRef<str>>(&self, paths: &[S], tags: &[T]) -> Result<()> {
        let drop: HashSet<String> = normalize_tags(tags).into_iter().collect();
        for path in paths {
            let kept: Vec<String> = self.tags_of(path.as_ref()).into_iter().filter(|t| !drop.contains(t)).collect();
            self.set_tags(path.as_ref(), &kept)?;
        }
        Ok(())
    }

    pub fn all_tags(&self) -> Result<Vec<(String, i64)>> {
        let mut counts: HashMap<String, i64> = HashMap::new();
        let mut statement = self.db.prepare("SELECT tags FROM media WHERE tags IS NOT NULL")?;
        for tags in statement.query_map([], |r| r.get::<_, String>(0))? {
            for tag in tags?.split(',').filter(|t| !t.is_empty()) {
                *counts.entry(tag.to_string()).or_default() += 1;
            }
        }
        let mut sorted: Vec<(String, i64)> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(sorted)
    }

    pub fn set_caption(&self, path: &str, caption: &str) -> Result<()> {
        let caption = caption.trim();
        self.db.execute("UPDATE media SET caption=? WHERE path=?",
                        params![(!caption.is_empty()).then_some(caption), path])?;
        Ok(())
    }

    pub fn statistics(&self) -> Result<Statistics> {
        let db = &self.db;
        let (total, photos, videos, bytes): (i64, Option<i64>, Option<i64>, Option<i64>) = db.query_row(
            "SELECT COUNT(*), SUM(kind='image'), SUM(kind='video'), SUM(size) FROM media", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        let pairs = |sql: &str| -> Result<Vec<(String, i64)>> {
            Ok(db.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
        };
        Ok(Statistics {
            total,
            photos: photos.unwrap_or(0),
            videos: videos.unwrap_or(0),
            bytes: bytes.unwrap_or(0),
            favorites: db.query_row("SELECT COUNT(*) FROM media WHERE favorite=1", [], |r| r.get(0))?,
            rated: db.query_row("SELECT COUNT(*) FROM media WHERE rating > 0", [], |r| r.get(0))?,
            by_year: pairs("SELECT IFNULL(substr(date,1,4),'unknown'), COUNT(*) FROM media GROUP BY 1 ORDER BY 1 DESC")?,
            by_camera: pairs("SELECT IFNULL(camera,'unknown'), COUNT(*) FROM media GROUP BY 1 ORDER BY 2 DESC LIMIT 12")?,
            by_month: db
                .prepare("SELECT CAST(substr(date,6,2) AS INTEGER), COUNT(*) FROM media WHERE length(date) >= 7 GROUP BY 1 ORDER BY 1")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?,
            busiest_days: pairs("SELECT date, COUNT(*) FROM media WHERE length(date)=10 GROUP BY date ORDER BY 2 DESC, 1 DESC LIMIT 10")?,
        })
    }

    pub fn export_csv(&self, target: &Path) -> Result<usize> {
        let rows = self.all()?;
        let mut file = std::io::BufWriter::new(fs::File::create(target)?);
        file.write_all("\u{feff}".as_bytes())?;
        let escape = |value: String| {
            if value.contains([';', '"', '\n', '\r']) {
                format!("\"{}\"", value.replace('"', "\"\""))
            } else {
                value
            }
        };
        writeln!(file, "{}\r", MEDIA_COLUMNS.join(";"))?;
        for row in &rows {
            let line: Vec<String> = MEDIA_COLUMNS.iter().map(|c| escape(row.csv_value(c))).collect();
            write!(file, "{}\r\n", line.join(";"))?;
        }
        file.flush()?;
        Ok(rows.len())
    }
}

// --------------------------------------------------------------------------- map

const LEAFLET: &str = "https://unpkg.com/leaflet@1.9.4/dist";
const CLUSTER: &str = "https://unpkg.com/leaflet.markercluster@1.5.3/dist";

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

pub fn file_uri(path: &Path) -> String {
    let text = util::path_string(&util::absolute(path)).replace('\\', "/");
    let encoded: String = text
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => (b as char).to_string(),
            other => format!("%{other:02X}"),
        })
        .collect();
    if encoded.starts_with('/') { format!("file://{encoded}") } else { format!("file:///{encoded}") }
}

/// Writes .cleanroom/map.html (Leaflet + OpenStreetMap) and returns its path.
/// Library paths of the photos the sensitive picture detector rated sensitive, when the Sensitive rule blurs them
/// (tables of the server's store, in the same catalogue). Empty when there is no such data.
pub fn sensitive_paths(library: &Path, threshold: f32) -> HashSet<String> {
    let file = library.join(".cleanroom").join("catalogue.sqlite");
    let Ok(db) = Connection::open_with_flags(&file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return HashSet::new();
    };
    let blurs: bool = db
        .query_row("SELECT blur FROM labels WHERE kind = 'sensitive' ORDER BY id LIMIT 1", [], |r| r.get::<_, i64>(0))
        .map(|b| b != 0)
        .unwrap_or(false);
    if !blurs {
        return HashSet::new();
    }
    let Ok(mut statement) = db.prepare("SELECT DISTINCT path FROM sensitivity WHERE score >= ?1") else {
        return HashSet::new();
    };
    statement
        .query_map(params![threshold], |r| r.get::<_, String>(0))
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

pub fn write_map(library: &Path, rows: &[MediaItem], thumbnail: Option<&dyn Fn(&Path) -> Option<PathBuf>>)
                 -> Result<PathBuf> {
    let mut points = Vec::new();
    for row in rows {
        let (Some(lat), Some(lon)) = (row.lat, row.lon) else { continue };
        let path = join_posix(library, &row.path);
        let thumb = thumbnail.and_then(|f| f(&path)).filter(|t| t.is_file());
        points.push(json!({
            "lat": lat, "lon": lon,
            "name": html_escape(&file_name(&path)),
            "date": html_escape(row.taken.as_deref().or(row.date.as_deref()).unwrap_or("")),
            "href": file_uri(&path),
            "thumb": thumb.map(|t| file_uri(&t)).unwrap_or_default(),
        }));
    }
    let data = serde_json::to_string(&points)?.replace("</", "<\\/");
    let target = library.join(".cleanroom").join("map.html");
    let count = points.len();
    let page = format!(r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Cleanroom - map</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="{LEAFLET}/leaflet.css">
<link rel="stylesheet" href="{CLUSTER}/MarkerCluster.css">
<link rel="stylesheet" href="{CLUSTER}/MarkerCluster.Default.css">
<style>html,body,#map{{height:100%;margin:0;background:#11151c;font-family:sans-serif}}
.photo img{{width:200px;border-radius:6px;display:block;margin-bottom:6px}}
.photo a{{color:#1d6fb8;font-weight:bold;text-decoration:none}}
#info{{position:absolute;z-index:1000;top:10px;left:50px;background:#181e27;color:#eef3f8;
padding:8px 12px;border-radius:8px;font-size:14px}}</style></head>
<body><div id="map"></div><div id="info">{count} geotagged item(s)</div>
<script src="{LEAFLET}/leaflet.js"></script>
<script src="{CLUSTER}/leaflet.markercluster.js"></script>
<script>
const points = {data};
const map = L.map("map");
L.tileLayer("https://tile.openstreetmap.org/{{z}}/{{x}}/{{y}}.png", {{
  maxZoom: 19, attribution: "&copy; OpenStreetMap contributors"}}).addTo(map);
const cluster = L.markerClusterGroup();
for (const p of points) {{
  const image = p.thumb ? `<img src="${{p.thumb}}" alt="">` : "";
  L.marker([p.lat, p.lon]).bindPopup(
    `<div class="photo">${{image}}<a href="${{p.href}}">${{p.name}}</a><br>${{p.date}}</div>`).addTo(cluster);
}}
map.addLayer(cluster);
if (points.length) map.fitBounds(cluster.getBounds(), {{padding: [30, 30], maxZoom: 15}});
else map.setView([20, 0], 2);
</script></body></html>
"#);
    fs::write(&target, page)?;
    Ok(target)
}

// --------------------------------------------------------------------------- devices

/// Mount points to search for a device: removable drives, SD cards, USB sticks, phones (gvfs).
pub fn mount_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
        let mask = unsafe { GetLogicalDrives() };
        let mut drives = Vec::new();
        for (index, letter) in ('A'..='Z').enumerate() {
            let root = format!("{letter}:\\");
            let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
            if mask & (1 << index) != 0 && unsafe { GetDriveTypeW(wide.as_ptr()) } == 2 {
                drives.push(PathBuf::from(root)); // DRIVE_REMOVABLE
            }
        }
        drives
    }
    #[cfg(not(windows))]
    {
        let bases: Vec<PathBuf> = if cfg!(target_os = "macos") {
            vec![PathBuf::from("/Volumes")]
        } else {
            let user = std::env::var("USER").unwrap_or_default();
            let uid = unsafe { libc::getuid() };
            vec![PathBuf::from("/run/media").join(&user), PathBuf::from("/media").join(&user),
                 PathBuf::from(format!("/run/user/{uid}/gvfs"))]
        };
        bases
            .iter()
            .filter_map(|base| fs::read_dir(base).ok())
            .flat_map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect::<Vec<_>>())
            .collect()
    }
}

/// Phones (MTP) and cameras (PTP) known to gvfs but not mounted yet, from `gio mount -li` and the names of the
/// folders already mounted under gvfs (`mtp:host=X` for `mtp://X/`).
fn unmounted_phones(listing: &str, mounted: &[String]) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.trim().strip_prefix("activation_root="))
        .filter(|root| root.starts_with("mtp://") || root.starts_with("gphoto2://"))
        .filter(|root| {
            let (scheme, host) = root.split_once("://").unwrap_or_default();
            let folder = format!("{scheme}:host={}", host.trim_end_matches('/'));
            !mounted.contains(&folder)
        })
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Mounts the phones and cameras plugged in but not mounted (Linux, through gvfs's `gio`), as a file manager would,
/// so that their DCIM folder can be found. A phone that refuses (locked, or not in file transfer mode) is tried again
/// at most every 30 seconds. Does nothing where `gio` is missing.
pub fn mount_phones() {
    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static TRIED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
        let Ok(output) = Command::new("gio").args(["mount", "-li"]).stderr(Stdio::null()).output() else { return };
        let uid = unsafe { libc::getuid() };
        let mounted: Vec<String> = fs::read_dir(format!("/run/user/{uid}/gvfs"))
            .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        for root in unmounted_phones(&String::from_utf8_lossy(&output.stdout), &mounted) {
            {
                let mut tried = TRIED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let tried = tried.get_or_insert_with(HashMap::new);
                if tried.get(&root).is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
                    continue;
                }
                tried.insert(root.clone(), Instant::now());
            }
            let status = Command::new("gio").args(["mount", &root]).stdout(Stdio::null()).stderr(Stdio::null()).status();
            match status {
                Ok(status) if status.success() => log::info!("Mounted {root}"),
                _ => log::debug!("Could not mount {root} yet (locked, or not in file transfer mode?)"),
            }
        }
    }
}

/// DCIM folders of plugged-in SD cards, USB sticks and phones (MTP through gvfs on Linux).
pub fn find_dcim(mounts: Option<Vec<PathBuf>>, depth: usize) -> Vec<PathBuf> {
    let mut result: HashSet<PathBuf> = HashSet::new();
    for mount in mounts.unwrap_or_else(mount_candidates) {
        let mut level = vec![mount];
        for _ in 0..=depth {
            let mut following = Vec::new();
            for folder in &level {
                let Ok(entries) = fs::read_dir(folder) else { continue };
                for child in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                    let name = file_name(&child);
                    if name.to_uppercase() == "DCIM" {
                        result.insert(child);
                    } else if !name.starts_with('.') {
                        following.push(child);
                    }
                }
            }
            following.truncate(50); // phones: "Internal storage", "SD card"...
            level = following;
        }
    }
    let mut sorted: Vec<PathBuf> = result.into_iter().collect();
    sorted.sort();
    sorted
}

// --------------------------------------------------------------------------- export and details

#[derive(Clone, Debug, Default)]
pub struct ExportOptions {
    pub max_side: Option<u32>,
    pub strip_metadata: bool,
    pub as_zip: bool,
    pub convert_heic: bool,
}

fn encode_jpeg(path: &Path, options: &ExportOptions) -> Result<Vec<u8>> {
    let picture = {
        let _slot = DECODE_SLOTS.acquire();
        media::decode_oriented(path)?
    };
    let mut picture = picture.to_rgb8();
    if let Some(side) = options.max_side {
        let (w, h) = imaging::fit_size(picture.width(), picture.height(), side, side);
        if (w, h) != picture.dimensions() {
            picture = image::imageops::resize(&picture, w, h, image::imageops::FilterType::Lanczos3);
        }
    }
    let mut data = crate::imaging::encode_jpeg(&picture, 90)?;
    if !options.strip_metadata {
        // Copy the original EXIF without the orientation (already applied).
        if let Ok(mut metadata) = little_exif::metadata::Metadata::new_from_path(path) {
            metadata.remove_tag(little_exif::exif_tag::ExifTag::Orientation(vec![1]));
            let _ = metadata.write_to_vec(&mut data, little_exif::filetype::FileExtension::JPEG);
        }
    }
    Ok(data)
}

/// Copies media to target (a folder, or a .zip file if as_zip).
///
/// max_side shrinks photos; strip_metadata removes EXIF and GPS; convert_heic produces compatible JPEGs.
pub fn export_files(paths: &[PathBuf], target: &Path, options: &ExportOptions,
                    progress: Option<&dyn Fn(usize, usize)>) -> Result<Report> {
    let mut archive = None;
    if options.as_zip {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        archive = Some(zip::ZipWriter::new(fs::File::create(target)?));
    } else {
        fs::create_dir_all(target)?;
    }
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let (mut exported, mut total) = (0u64, 0u64);
    let mut used: HashSet<String> = HashSet::new();
    for (index, path) in paths.iter().enumerate() {
        let extension = util::suffix_lower(path);
        let heic = imaging::HEIF_EXTENSIONS.contains(&extension.as_str());
        let convert = !media::is_video(path) && (options.max_side.is_some() || options.strip_metadata
                                                  || (options.convert_heic && heic));
        let suffix = if convert { ".jpg".to_string() } else { util::suffix(path) };
        let stem = util::stem(path);
        let mut name = format!("{stem}{suffix}");
        let mut number = 1;
        while used.contains(&name.to_lowercase()) || (archive.is_none() && target.join(&name).exists()) {
            name = format!("{stem} ({number}){suffix}");
            number += 1;
        }
        used.insert(name.to_lowercase());
        let outcome = (|| -> Result<u64> {
            if convert {
                let data = encode_jpeg(path, options)?;
                match archive.as_mut() {
                    Some(zip) => {
                        zip.start_file(name.as_str(), stored)?;
                        zip.write_all(&data)?;
                    }
                    None => {
                        util::throttle(data.len());
                        fs::write(target.join(&name), &data)?
                    }
                }
                Ok(data.len() as u64)
            } else {
                match archive.as_mut() {
                    Some(zip) => {
                        zip.start_file(name.as_str(), stored)?;
                        std::io::copy(&mut util::Throttled(fs::File::open(path)?), zip)?;
                    }
                    None => {
                        let destination = target.join(&name);
                        util::copy_gently(&mut fs::File::open(path)?, &mut fs::File::create(&destination)?)?;
                        util::copy_stat(path, &destination);
                    }
                }
                Ok(util::stat(path)?.size)
            }
        })();
        match outcome {
            Ok(size) => {
                total += size;
                exported += 1;
            }
            Err(_) => {
                if archive.is_none() {
                    util::remove_file_quiet(&target.join(&name));
                }
            }
        }
        if let Some(progress) = progress {
            progress(index + 1, paths.len());
        }
    }
    if let Some(zip) = archive {
        zip.finish()?;
    }
    Ok(json!({"exported": exported, "bytes": total}))
}

/// Readable shooting details (aperture, shutter speed, ISO...), in display order.
pub fn exif_details(path: &Path) -> Vec<(String, String)> {
    let mut details = Vec::new();
    let Some((width, height)) = imaging::dimensions(path) else { return details };
    details.push(("Dimensions".into(), format!("{width} × {height}")));
    let Some(exif) = imaging::read_exif(path) else { return details };
    let camera = [exif.make.as_deref(), exif.model.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
    if !camera.trim().is_empty() {
        details.push(("Camera".into(), camera.trim().to_string()));
    }
    if let Some(lens) = &exif.lens {
        details.push(("Lens".into(), lens.clone()));
    }
    if let Some(f) = exif.fnumber.filter(|v| *v > 0.0) {
        details.push(("Aperture".into(), format!("f/{f:.1}")));
    }
    if let Some(exposure) = exif.exposure.filter(|v| *v > 0.0) {
        let text = if exposure < 1.0 { format!("1/{} s", (1.0 / exposure).round()) } else { format!("{exposure} s") };
        details.push(("Shutter speed".into(), text));
    }
    if let Some(iso) = exif.iso.filter(|v| *v > 0) {
        details.push(("ISO".into(), iso.to_string()));
    }
    if let Some(focal) = exif.focal.filter(|v| *v > 0.0) {
        details.push(("Focal length".into(), format!("{focal} mm")));
    }
    if let Some(focal) = exif.focal35.filter(|v| *v > 0) {
        details.push(("Focal length (35 mm equiv.)".into(), format!("{focal} mm")));
    }
    if let Some(flash) = exif.flash {
        details.push(("Flash".into(), if flash & 1 != 0 { "fired" } else { "did not fire" }.into()));
    }
    if let Some(software) = &exif.software {
        details.push(("Software".into(), software.clone()));
    }
    details
}

// --------------------------------------------------------------------------- library merging

/// Imports the dedup of another Cleanroom library and carries over its favorites, albums, ratings and tags.
pub fn merge_library(library: &Path, other: &Path, callback: Callback, cancel: Flag, sensitivity: &str)
                     -> Result<Report> {
    if other.join("dedup").is_dir() {
        crate::migrate::library(other)?;
    }
    let other_catalogue = other.join(".cleanroom").join("catalogue.sqlite");
    if !other.join("dedup").is_dir() || !other_catalogue.is_file() {
        return Err(anyhow!("This folder is not a Cleanroom library (dedup and .cleanroom expected)."));
    }
    if util::norm(&util::resolve(other)) == util::norm(&util::resolve(library)) {
        return Err(anyhow!("Choose a library other than this one."));
    }
    let mut result = {
        let options = SorterOptions { callback, cancel, sensitivity: sensitivity.into(), ..SorterOptions::default() };
        let mut sorter = PhotoSorter::with_options(library, options)?;
        sorter.process(&other.join("dedup"), false, false, false, false)?
    };
    type MediaRow = (String, i64, Vec<(String, rusqlite::types::Value)>);
    let (sha_of, media, albums): (HashMap<String, String>, Vec<MediaRow>, Vec<(String, String)>) = (|| -> Result<_> {
        let source = Connection::open_with_flags(&other_catalogue, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let sha_of: HashMap<String, String> = source
            .prepare("SELECT sha, canonical FROM known")?
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(0)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let columns: HashSet<String> = source
            .prepare("PRAGMA table_info(media)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<_>>()?;
        if columns.is_empty() {
            return Ok((sha_of, Vec::new(), Vec::new()));
        }
        let extra: Vec<&str> = ["rating", "tags", "caption"].into_iter().filter(|c| columns.contains(*c)).collect();
        let sql = format!("SELECT path, favorite{} FROM media", extra.iter().map(|c| format!(", {c}")).collect::<String>());
        let media: Vec<MediaRow> = source
            .prepare(&sql)?
            .query_map([], |r| {
                let values = extra.iter().enumerate()
                    .map(|(i, name)| Ok((name.to_string(), r.get::<_, rusqlite::types::Value>(i + 2)?)))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0), values))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let albums: Vec<(String, String)> = source
            .prepare("SELECT a.name, i.path FROM albums a JOIN album_items i ON i.album_id = a.id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok((sha_of, media, albums))
    })()
    .unwrap_or_default();
    let mut catalog = Catalog::open(library)?;
    catalog.refresh(None, None, None)?;
    let ours: HashMap<String, String> = catalog
        .db
        .prepare("SELECT sha, canonical FROM known")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let here = |path: &str| sha_of.get(path).and_then(|sha| ours.get(sha)).cloned();
    let (mut favourites, mut tagged) = (0u64, 0u64);
    for (path, favorite, values) in &media {
        let Some(target) = here(path) else { continue };
        if *favorite != 0 {
            catalog.set_favorite(&target, true)?;
            favourites += 1;
        }
        let meaningful = values.iter().any(|(_, v)| !matches!(v, rusqlite::types::Value::Null)
            && *v != rusqlite::types::Value::Text(String::new()) && *v != rusqlite::types::Value::Integer(0));
        if !values.is_empty() && meaningful {
            let assignments = values.iter().map(|(name, _)| format!("{name}=COALESCE(NULLIF({name}, ''), ?)"))
                .collect::<Vec<_>>().join(", ");
            let mut bound: Vec<rusqlite::types::Value> = values.iter().map(|(_, v)| v.clone()).collect();
            bound.push(rusqlite::types::Value::Text(target.clone()));
            catalog.db.execute(&format!("UPDATE media SET {assignments} WHERE path=?"), params_from_iter(bound.iter()))?;
            tagged += 1;
        }
    }
    let mut album_ids: HashMap<String, i64> = HashMap::new();
    let mut in_albums = 0u64;
    for (name, path) in &albums {
        if let Some(target) = here(path) {
            let id = match album_ids.get(name) {
                Some(id) => *id,
                None => {
                    let id = catalog.create_album(name)?;
                    album_ids.insert(name.clone(), id);
                    id
                }
            };
            catalog.add_to_album(id, &[target])?;
            in_albums += 1;
        }
    }
    sorter::merge(&mut result, json!({"favourites": favourites, "albums": album_ids.len(),
                                      "album_items": in_albums, "annotated": tagged}));
    Ok(result)
}

/// Associated thumbnail (used by the map and the gallery).
pub fn thumbnail_path(library: &Path, path: &Path) -> Option<PathBuf> {
    media::thumbnail_key(path).ok().map(|key| library.join(".cleanroom").join("thumbnails").join(format!("{key}.jpg")))
}

pub fn shared(library: &Path) -> Result<Arc<std::sync::Mutex<Catalog>>> {
    Ok(Arc::new(std::sync::Mutex::new(Catalog::open(library)?)))
}

pub fn statistics_json(stats: &Statistics) -> Value {
    serde_json::to_value(stats).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {

    #[test]
    fn sensitive_paths_follow_the_detector_and_the_rule() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path();
        std::fs::create_dir_all(library.join(".cleanroom")).unwrap();
        assert!(sensitive_paths(library, 0.8).is_empty(), "no catalogue");
        let db = Connection::open(library.join(".cleanroom/catalogue.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE labels (id INTEGER PRIMARY KEY, name TEXT, kind TEXT, blur INTEGER);
                          CREATE TABLE sensitivity (path TEXT, model TEXT, score REAL, created TEXT);
                          INSERT INTO labels (name, kind, blur) VALUES ('Sensitive', 'sensitive', 1);
                          INSERT INTO sensitivity VALUES ('dedup/a.jpg', 'm', 0.95, ''), ('dedup/b.jpg', 'm', 0.2, '');").unwrap();
        assert_eq!(sensitive_paths(library, 0.8), HashSet::from(["dedup/a.jpg".to_string()]));
        db.execute("UPDATE labels SET blur = 0", []).unwrap();
        assert!(sensitive_paths(library, 0.8).is_empty(), "the rule no longer blurs");
    }

    use super::*;

    #[test]
    fn plugged_phones_not_mounted_yet_are_found() {
        let listing = "Drive(0): Samsung SSD\nVolume(0): CPH2697\n  Type: GProxyVolume (GProxyVolumeMonitorMTP)\n  \
                       activation_root=mtp://OPPO_CPH2697_SERIAL/\nVolume(1): Camera\n  activation_root=gphoto2://Canon/\n\
                       Volume(2): USB stick\n  activation_root=file:///run/media/stick\n";
        assert_eq!(unmounted_phones(listing, &[]), ["gphoto2://Canon/", "mtp://OPPO_CPH2697_SERIAL/"]);
        let mounted = ["mtp:host=OPPO_CPH2697_SERIAL".to_string()];
        assert_eq!(unmounted_phones(listing, &mounted), ["gphoto2://Canon/"], "already mounted: left alone");
        assert!(unmounted_phones("", &[]).is_empty());
    }

    #[test]
    fn date_queries() {
        assert_eq!(date_query("2023").as_deref(), Some("2023"));
        assert_eq!(date_query("2023-5").as_deref(), Some("2023-05"));
        assert_eq!(date_query("05/2023").as_deref(), Some("2023-05"));
        assert_eq!(date_query("may 2023").as_deref(), Some("2023-05"));
        assert_eq!(date_query("Sept. 2023").as_deref(), Some("2023-09"));
        assert_eq!(date_query("14 August 2023").as_deref(), Some("2023-08-14"));
        assert_eq!(date_query("Aug 14, 2023").as_deref(), Some("2023-08-14"));
        assert_eq!(date_query("14 aug 14 2023"), None);
        assert_eq!(date_query("14/08/2023").as_deref(), Some("2023-08-14"));
        assert_eq!(date_query("2023-13"), None);
        assert_eq!(date_query("cat"), None);
    }

    #[test]
    fn tags() {
        assert_eq!(normalize_tags(&["  Beach ; Café,beach", ""]), vec!["beach", "café"]);
    }
}
