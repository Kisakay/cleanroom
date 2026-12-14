//! The sorter: import, duplicates, archives, cleanup, review, integrity, filing, backup, storage.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::exifedit::{self, ExifEdit};
use super::migrate;
use super::media::{
    self, aspect_close, capture_date, date_stem, datetime_value, filename_date, folder_month, hamming, iter_media,
    match_label, media_info, pixel_digest, sha256, sorted_casefold, usable_taken, video_match, visual_difference,
    Extensions, MediaInfo, SidecarFinder, FINGERPRINT_VERSION, MATCH_IDENTICAL, MAX_CANDIDATES, MIN_DETAIL,
};
use super::util::{
    self, discard, file_name, fold, inside, join_posix, norm, now, posix_name, posix_parent, relative_posix,
    remove_empty_parents, size_text, suffix_lower, Callback, Cancelled, Flag, LibraryLock, SourceError, Stat,
};

pub type Report = Value;
/// password_provider(archive, retry) -> password, called from the import thread.
pub type PasswordProvider = Arc<dyn Fn(&Path, bool) -> Option<String> + Send + Sync>;

// --------------------------------------------------------------------------- settings

#[derive(Clone, Copy, Debug)]
pub struct Thresholds {
    pub aspect: f64,
    pub pixel_dp: u32,
    pub visual_dp: u32,
    pub visual_dd: u32,
    pub visual_mean: f64,
    pub visual_strong: f64,
    pub meta_limit: u32,
    pub meta_limit_subsec: u32,
    pub meta_mean: f64,
    pub meta_strong: f64,
}

pub const NORMAL: Thresholds = Thresholds {
    aspect: 0.02, pixel_dp: 6, visual_dp: 4, visual_dd: 8, visual_mean: 5.0, visual_strong: 0.005,
    meta_limit: 8, meta_limit_subsec: 12, meta_mean: 10.0, meta_strong: 0.03,
};
pub const LARGE: Thresholds = Thresholds {
    aspect: 0.03, pixel_dp: 8, visual_dp: 7, visual_dd: 12, visual_mean: 8.0, visual_strong: 0.015,
    meta_limit: 12, meta_limit_subsec: 16, meta_mean: 14.0, meta_strong: 0.06,
};

/// Comparison thresholds per sensitivity level ("exact" = SHA-256 only).
pub const SENSITIVITY_LABELS: &[(&str, &str)] = &[
    ("exact", "Strict: identical content only"),
    ("normal", "Normal: formats, pixels, metadata and recompressed copies"),
    ("large", "Loose: also tolerates light edits and heavy compression"),
];

pub const LAYOUTS: &[(&str, &str)] = &[
    ("month", "Year / month  (2024/07)"),
    ("day", "Year / month / day  (2024/07/14)"),
    ("year", "Year  (2024)"),
    ("camera", "Camera / year / month  (google pixel 7/2024/07)"),
];

/// Unfinished copies, removed by the cache cleanup.
pub const PARTIAL_SUFFIXES: &[&str] = &[".partial-copy", ".partial", ".tmp"];
const ROTATE_CW: &[(u16, u16)] = &[(1, 6), (6, 3), (3, 8), (8, 1), (2, 7), (7, 4), (4, 5), (5, 2)];

fn safe_folder(name: &str) -> String {
    static UNSAFE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"[<>:"/\\|?*\x00-\x1f]+"#).unwrap());
    let cleaned = UNSAFE.replace_all(name, " ");
    let cleaned = cleaned.trim_matches(|c| c == ' ' || c == '.');
    let cleaned: String = cleaned.chars().take(60).collect();
    if cleaned.is_empty() { "unknown-camera".into() } else { cleaned }
}

/// Relative filing folder ("2024/07", "unknown-date"...).
pub fn layout_bucket(layout: &str, date: Option<&str>, camera: Option<&str>) -> String {
    let Some(date) = date.filter(|d| d.len() >= 7) else {
        return if layout == "camera" {
            format!("{}/unknown-date", safe_folder(camera.unwrap_or("")))
        } else {
            "unknown-date".into()
        };
    };
    // Date from the catalogue: only slice it if it really is YYYY-MM(-DD), so nothing can panic.
    let (Some(year), Some(month)) = (date.get(..4), date.get(5..7)) else { return "unknown-date".into() };
    if !year.bytes().all(|b| b.is_ascii_digit()) || !month.bytes().all(|b| b.is_ascii_digit()) {
        return "unknown-date".into();
    }
    match layout {
        "year" => year.into(),
        "day" if date.get(8..10).is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit())) => {
            format!("{year}/{month}/{}", &date[8..10])
        }
        "camera" => format!("{}/{year}/{month}", safe_folder(camera.unwrap_or(""))),
        _ => format!("{year}/{month}"),
    }
}

// --------------------------------------------------------------------------- similarity index

#[derive(Clone, Debug)]
pub struct Entry {
    pub sha: String,
    pub path: String,
    pub size: u64,
    pub date: Option<String>,
    pub date_source: Option<String>,
    pub info: MediaInfo,
}

/// In-memory index of the dedup contents, to find near-duplicates quickly.
#[derive(Default)]
pub struct SimilarityIndex {
    pub entries: HashMap<String, Entry>,
    by_taken: HashMap<(String, String), HashSet<String>>,
    // 8 segments of 8 bits: two fingerprints at most 7 bits apart share at least one.
    by_segment: [HashMap<u8, HashSet<String>>; 8],
    by_pixel: HashMap<String, HashSet<String>>,
}

impl SimilarityIndex {
    fn keys(info: &MediaInfo) -> (Option<(String, String)>, Vec<u8>) {
        let taken = usable_taken(info.taken.as_deref()).then(|| (info.kind.clone(), info.taken.clone().unwrap()));
        let mut segments = Vec::new();
        if (info.kind == "image" || info.kind == "video") && info.detail >= MIN_DETAIL {
            if let Some(phash) = info.phash {
                segments = (0..8).map(|i| ((phash >> (i * 8)) & 0xFF) as u8).collect();
            }
        }
        (taken, segments)
    }

    pub fn add(&mut self, entry: Entry) {
        if entry.info.kind != "image" && entry.info.kind != "video" {
            return;
        }
        self.remove(&entry.sha);
        let (taken, segments) = Self::keys(&entry.info);
        if let Some(taken) = taken {
            self.by_taken.entry(taken).or_default().insert(entry.sha.clone());
        }
        for (index, segment) in segments.iter().enumerate() {
            self.by_segment[index].entry(*segment).or_default().insert(entry.sha.clone());
        }
        if let Some(pixel) = entry.info.pixel.as_ref().filter(|p| !p.is_empty()) {
            self.by_pixel.entry(pixel.clone()).or_default().insert(entry.sha.clone());
        }
        self.entries.insert(entry.sha.clone(), entry);
    }

    pub fn remove(&mut self, sha: &str) {
        let Some(entry) = self.entries.remove(sha) else { return };
        let (taken, segments) = Self::keys(&entry.info);
        if let Some(taken) = taken {
            if let Some(set) = self.by_taken.get_mut(&taken) {
                set.remove(sha);
            }
        }
        for (index, segment) in segments.iter().enumerate() {
            if let Some(set) = self.by_segment[index].get_mut(segment) {
                set.remove(sha);
            }
        }
        if let Some(pixel) = entry.info.pixel.as_ref().filter(|p| !p.is_empty()) {
            if let Some(set) = self.by_pixel.get_mut(pixel) {
                set.remove(sha);
            }
        }
    }

    pub fn set_pixel(&mut self, sha: &str, pixel: &str) {
        if let Some(entry) = self.entries.get_mut(sha) {
            entry.info.pixel = Some(pixel.to_string());
        }
        if !pixel.is_empty() {
            self.by_pixel.entry(pixel.to_string()).or_default().insert(sha.to_string());
        }
    }

    pub fn candidates(&self, info: &MediaInfo) -> Vec<Entry> {
        let (taken, segments) = Self::keys(info);
        let mut found: HashSet<&String> = HashSet::new();
        if let Some(taken) = taken {
            if let Some(set) = self.by_taken.get(&taken) {
                found.extend(set);
            }
        }
        if let Some(pixel) = info.pixel.as_ref().filter(|p| !p.is_empty()) {
            if let Some(set) = self.by_pixel.get(pixel) {
                found.extend(set);
            }
        }
        for (index, segment) in segments.iter().enumerate() {
            if let Some(set) = self.by_segment[index].get(segment) {
                found.extend(set);
            }
        }
        let mut entries: Vec<Entry> = found.into_iter().filter_map(|sha| self.entries.get(sha).cloned()).collect();
        entries.sort_by(|a, b| {
            let key = |e: &Entry| if info.phash.is_some() { hamming(info.phash, e.info.phash) } else { 0 };
            key(a).cmp(&key(b)).then_with(|| a.sha.cmp(&b.sha))
        });
        entries.truncate(MAX_CANDIDATES);
        entries
    }
}

fn to_db(value: Option<u64>) -> Option<i64> {
    value.map(|v| v as i64)
}

fn from_db(value: Option<i64>) -> Option<u64> {
    value.map(|v| v as u64)
}

// --------------------------------------------------------------------------- parallel work

/// Progress, pause and cancellation, shared with the worker threads.
#[derive(Clone)]
pub struct Control {
    pub callback: Callback,
    pub cancel: Flag,
    pub pause: Flag,
}

impl Control {
    pub fn emit(&self, phase: &str, current: usize, total: usize, message: &str) -> Result<()> {
        (self.callback)(phase, current, total, message);
        while self.pause.is_set() && !self.cancel.is_set() {
            std::thread::sleep(Duration::from_millis(200)); // paused: wait without losing anything
        }
        if self.cancel.is_set() {
            return Err(Cancelled("Import cancelled. Copies already finished are kept.".into()).into());
        }
        Ok(())
    }
}

/// Runs func on every item in parallel; failures are recorded and yield None.
pub fn parallel<T: Sync, R: Send>(
    control: &Control,
    errors: &mut Vec<String>,
    items: &[T],
    workers: usize,
    phase: &str,
    describe: impl Fn(&T) -> String,
    func: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<Option<R>>> {
    let mut results: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    if items.is_empty() {
        return Ok(results);
    }
    let next = AtomicUsize::new(0);
    let stop = Flag::new();
    let capital = {
        let mut chars = phase.chars();
        chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
    };
    let outcome = std::thread::scope(|scope| -> Result<()> {
        let (sender, receiver) = mpsc::channel();
        for _ in 0..workers.max(1).min(items.len()) {
            let sender = sender.clone();
            let (next, stop, func) = (&next, &stop, &func);
            std::thread::Builder::new()
                .name("cleanroom".into())
                .spawn_scoped(scope, move || loop {
                    if stop.is_set() {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= items.len() {
                        break;
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func(&items[index])))
                        .unwrap_or_else(|_| Err(anyhow!("internal error")));
                    if sender.send((index, result)).is_err() {
                        break;
                    }
                })
                .expect("worker thread");
        }
        drop(sender);
        for (done, (index, result)) in receiver.iter().enumerate() {
            match result {
                Ok(value) => results[index] = Some(value),
                Err(error) => errors.push(format!("{}: {error:#}", describe(&items[index]))),
            }
            if let Err(error) =
                control.emit(phase, done + 1, items.len(), &format!("{capital}: {}", describe(&items[index])))
            {
                stop.set();
                return Err(error);
            }
        }
        Ok(())
    });
    util::release_memory();
    outcome.map(|_| results)
}

// --------------------------------------------------------------------------- structured results

#[derive(Clone, Debug, Serialize)]
pub struct Pair {
    pub id: i64,
    pub keep_sha: String,
    pub keep_path: String,
    pub other_sha: String,
    pub other_path: String,
    pub reason: String,
    pub status: String,
    pub created: Option<String>,
    pub label: String,
    pub keep_exists: bool,
    pub keep_size: u64,
    pub keep_dims: (u32, u32),
    pub other_exists: bool,
    pub other_size: u64,
    pub other_dims: (u32, u32),
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportRun {
    pub started: Option<String>,
    pub finished: Option<String>,
    pub source: Option<String>,
    pub unique: i64,
    pub duplicates: i64,
    pub rejected: i64,
    pub bytes: i64,
    pub saved_bytes: i64,
    pub errors: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DateSuggestion {
    pub path: String,
    pub date: String,
    pub origin: String,
}

#[derive(Clone, Debug)]
pub struct ImportFilters {
    pub patterns: Vec<String>,
    pub min_kb: u64,
    pub photos: bool,
    pub videos: bool,
    pub raw: bool,
}

#[derive(Clone, Debug)]
struct Known {
    canonical: String,
    capture_date: Option<String>,
    master: i64,
}

#[derive(Default)]
struct Stats {
    current: usize,
    total: usize,
    unique: u64,
    duplicates: u64,
    promoted: u64,
    bytes: u64,
    reasons: BTreeMap<String, u64>,
    reason_order: Vec<String>,
    details: Vec<Value>,
}

impl Stats {
    fn reason(&mut self, reason: &str) {
        if !self.reasons.contains_key(reason) {
            self.reason_order.push(reason.to_string());
        }
        *self.reasons.entry(reason.to_string()).or_default() += 1;
    }
}

type Member = (PathBuf, Stat);

// --------------------------------------------------------------------------- options

#[derive(Clone)]
pub struct SorterOptions {
    pub callback: Callback,
    pub cancel: Flag,
    pub pause: Flag,
    pub sensitivity: String,
    pub workers: Option<usize>,
    pub password_provider: Option<PasswordProvider>,
    /// Shared list: this is how the interface remembers the passwords entered during the session.
    pub zip_passwords: Arc<Mutex<Vec<String>>>,
    /// Larger archives are skipped (automatic import: a 50 GB archive must not be read unless someone asked
    /// for it). None: no limit.
    pub max_archive_bytes: Option<u64>,
    /// Source cleanup: emptied folders stay in place (camera, phone: DCIM/Camera...).
    pub keep_folders: bool,
}

impl Default for SorterOptions {
    fn default() -> Self {
        Self {
            callback: util::silent_callback(),
            cancel: Flag::new(),
            pause: Flag::new(),
            sensitivity: "normal".into(),
            workers: None,
            password_provider: None,
            zip_passwords: Arc::new(Mutex::new(Vec::new())),
            max_archive_bytes: None,
            keep_folders: false,
        }
    }
}

// --------------------------------------------------------------------------- sorter

pub struct PhotoSorter {
    pub library: PathBuf,
    pub control: Control,
    pub sensitivity: String,
    pub similar: bool,
    thresholds: Thresholds,
    password_provider: Option<PasswordProvider>,
    pub zip_passwords: Arc<Mutex<Vec<String>>>,
    pub workers: usize,
    pub control_dir: PathBuf,
    excluded: Vec<PathBuf>,
    pub db: Connection,
    sidecars: Arc<SidecarFinder>,
    index: Option<SimilarityIndex>,
    exclusions: HashSet<(String, String)>,
    pub errors: Vec<String>,
    dry_run: bool,
    saved_bytes: u64,
    needed_bytes: u64,
    filters: Option<ImportFilters>,
    run_archives: Vec<PathBuf>,
    declined: bool,
    max_archive_bytes: Option<u64>,
    keep_folders: bool,
    batch: Option<String>,
}

pub fn open_catalogue(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    Ok(db)
}

impl PhotoSorter {
    pub fn open(library: &Path) -> Result<Self> {
        Self::with_options(library, SorterOptions::default())
    }

    pub fn with_options(library: &Path, options: SorterOptions) -> Result<Self> {
        let library = util::resolve(library);
        if !SENSITIVITY_LABELS.iter().any(|(key, _)| *key == options.sensitivity) {
            return Err(anyhow!("Unknown sensitivity: {}", options.sensitivity));
        }
        migrate::library(&library)?;
        let control_dir = library.join(migrate::CONTROL_DIR);
        fs::create_dir_all(&control_dir)?;
        let _ = fs::create_dir(library.join("dedup"));
        let _ = fs::create_dir(library.join("duplicates"));
        let excluded = vec![library.join("dedup"), library.join("duplicates"), control_dir.clone()];
        let db = open_catalogue(&control_dir.join("catalogue.sqlite"))?;
        // WAL + NORMAL: no corruption possible, at worst the last writes are lost on a power cut ("planned"
        // copies are resumed on the next launch). FULL did one fsync per row: hundreds of thousands of flushes
        // for a big import.
        db.pragma_update(None, "synchronous", "NORMAL")?;
        let thresholds = if options.sensitivity == "large" { LARGE } else { NORMAL };
        let mut sorter = Self {
            similar: options.sensitivity != "exact",
            sensitivity: options.sensitivity.clone(),
            thresholds,
            password_provider: options.password_provider.clone(),
            max_archive_bytes: options.max_archive_bytes,
            keep_folders: options.keep_folders,
            zip_passwords: options.zip_passwords.clone(),
            workers: options.workers.unwrap_or_else(|| util::cpu_count().clamp(2, 8)),
            control: Control { callback: options.callback.clone(), cancel: options.cancel.clone(),
                               pause: options.pause.clone() },
            library,
            control_dir,
            excluded,
            db,
            sidecars: Arc::new(SidecarFinder::new()),
            index: None,
            exclusions: HashSet::new(),
            errors: Vec::new(),
            dry_run: false,
            saved_bytes: 0,
            needed_bytes: 0,
            filters: None,
            run_archives: Vec::new(),
            declined: false,
            batch: None,
        };
        sorter.schema()?;
        // Remembered archive passwords (in plain text, at the user's request): tried first.
        let saved: Vec<String> = sorter
            .db
            .prepare("SELECT password FROM zip_passwords ORDER BY added DESC")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        {
            let mut passwords = sorter.zip_passwords.lock().unwrap_or_else(|e| e.into_inner());
            passwords.retain(|p| !p.is_empty());
            for password in saved {
                if !passwords.contains(&password) {
                    passwords.push(password);
                }
            }
        }
        Ok(sorter)
    }

    fn columns(&self, table: &str) -> Result<HashSet<String>> {
        let mut statement = self.db.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = statement.query_map([], |row| row.get::<_, String>(1))?.collect::<rusqlite::Result<_>>()?;
        Ok(names)
    }

    fn schema(&mut self) -> Result<()> {
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS known (
                sha TEXT PRIMARY KEY, size INTEGER NOT NULL,
                canonical TEXT NOT NULL, capture_date TEXT, date_source TEXT
            );
            CREATE TABLE IF NOT EXISTS imports (
                id INTEGER PRIMARY KEY, source TEXT NOT NULL,
                size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
                sha TEXT NOT NULL, destination TEXT NOT NULL,
                status TEXT NOT NULL, imported_at TEXT,
                UNIQUE(source, size, mtime_ns)
            );
            CREATE TABLE IF NOT EXISTS archives (
                source TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER,
                sha TEXT, extraction TEXT
            );
            CREATE TABLE IF NOT EXISTS fingerprints (
                sha TEXT PRIMARY KEY, algo INTEGER NOT NULL, kind TEXT,
                width INTEGER, height INTEGER, phash INTEGER, dhash INTEGER,
                detail REAL, taken TEXT, subsec TEXT, camera TEXT,
                duration REAL, pixel TEXT
            );",
        )?;
        if !self.columns("known")?.contains("master") {
            // master = 1: this content is the reference copy filed in dedup.
            self.db.execute("ALTER TABLE known ADD COLUMN master INTEGER NOT NULL DEFAULT 1", [])?;
        }
        if !self.columns("imports")?.contains("reason") {
            self.db.execute("ALTER TABLE imports ADD COLUMN reason TEXT", [])?;
        }
        let pairs = self.columns("pairs")?;
        for name in ["from_keep", "from_other", "batch"] {
            if !pairs.is_empty() && !pairs.contains(name) {
                self.db.execute(&format!("ALTER TABLE pairs ADD COLUMN {name} TEXT"), [])?;
            }
        }
        self.db.execute("CREATE INDEX IF NOT EXISTS known_canonical ON known(canonical)", [])?;
        self.db.execute("CREATE INDEX IF NOT EXISTS imports_destination ON imports(destination)", [])?;
        let media = self.columns("media")?;
        if !media.is_empty() {
            for (name, kind) in [("sharpness", "REAL"), ("screenshot", "INTEGER"), ("added", "TEXT"),
                                 ("rating", "INTEGER"), ("tags", "TEXT"), ("caption", "TEXT")] {
                if !media.contains(name) {
                    self.db.execute(&format!("ALTER TABLE media ADD COLUMN {name} {kind}"), [])?;
                }
            }
        }
        let archives = self.columns("archives")?;
        // incomplete: some files could not be extracted; declined: password refused or not given for this
        // version of the archive (we no longer ask for it); imported: every media file is verified in the
        // library, the extraction is deleted.
        for name in ["incomplete", "declined", "imported"] {
            if !archives.contains(name) {
                self.db.execute(&format!("ALTER TABLE archives ADD COLUMN {name} INTEGER NOT NULL DEFAULT 0"), [])?;
            }
        }
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
            CREATE TABLE IF NOT EXISTS zip_passwords (password TEXT PRIMARY KEY, added TEXT);
            CREATE TABLE IF NOT EXISTS rejected (sha TEXT PRIMARY KEY, name TEXT, added TEXT);
            CREATE TABLE IF NOT EXISTS import_runs (
                id INTEGER PRIMARY KEY, started TEXT, finished TEXT, source TEXT,
                unique_count INTEGER, duplicates INTEGER, rejected INTEGER, bytes INTEGER,
                saved_bytes INTEGER, errors INTEGER
            );
            CREATE TABLE IF NOT EXISTS media (
                path TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER, kind TEXT,
                date TEXT, taken TEXT, camera TEXT, lat REAL, lon REAL,
                width INTEGER, height INTEGER, favorite INTEGER NOT NULL DEFAULT 0,
                sharpness REAL, screenshot INTEGER, added TEXT, rating INTEGER, tags TEXT, caption TEXT
            );
            CREATE INDEX IF NOT EXISTS media_date ON media(date);
            CREATE TABLE IF NOT EXISTS albums (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL);
            CREATE TABLE IF NOT EXISTS album_items (
                album_id INTEGER NOT NULL, path TEXT NOT NULL, PRIMARY KEY(album_id, path)
            );
            CREATE TABLE IF NOT EXISTS pairs (
                id INTEGER PRIMARY KEY, keep_sha TEXT NOT NULL, keep_path TEXT NOT NULL,
                other_sha TEXT NOT NULL, other_path TEXT NOT NULL, reason TEXT NOT NULL,
                status TEXT NOT NULL, created TEXT, from_keep TEXT, from_other TEXT, batch TEXT,
                UNIQUE(keep_sha, other_sha)
            );
            CREATE TABLE IF NOT EXISTS exclusions (
                sha_a TEXT NOT NULL, sha_b TEXT NOT NULL, PRIMARY KEY(sha_a, sha_b)
            );
            CREATE TABLE IF NOT EXISTS verifications (path TEXT PRIMARY KEY, verified_at TEXT NOT NULL);",
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ helpers

    fn emit(&self, phase: &str, current: usize, total: usize, message: &str) -> Result<()> {
        self.control.emit(phase, current, total, message)
    }

    fn error(&mut self, subject: &Path, message: impl std::fmt::Display) {
        let name = file_name(subject);
        let name = if name.is_empty() { util::path_string(subject) } else { name };
        self.errors.push(format!("{name}: {message}"));
    }

    /// Path inside the library (or an absolute path as is, in a dry run).
    pub fn lib(&self, relative: &str) -> PathBuf {
        if Path::new(relative).is_absolute() {
            PathBuf::from(relative)
        } else {
            join_posix(&self.library, relative)
        }
    }

    fn rel(&self, path: &Path) -> String {
        relative_posix(path, &self.library).unwrap_or_else(|| util::path_string(path))
    }

    fn lock(&self) -> Result<LibraryLock> {
        LibraryLock::acquire(&self.library)
    }

    fn take_errors(&self) -> Value {
        json!(self.errors)
    }

    // ------------------------------------------------------------------ settings

    pub fn setting(&self, key: &str) -> Option<String> {
        self.db
            .query_row("SELECT value FROM settings WHERE key=?", [key], |row| row.get::<_, Option<String>>(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute("INSERT OR REPLACE INTO settings VALUES(?,?)", params![key, value])?;
        Ok(())
    }

    pub fn layout(&self) -> String {
        let value = self.setting("layout").unwrap_or_else(|| "month".into());
        if LAYOUTS.iter().any(|(key, _)| *key == value) { value } else { "month".into() }
    }

    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.setting(key).map(|v| v == "1").unwrap_or(default)
    }

    /// Identical duplicates as hard links: no extra disk space.
    pub fn hardlinks(&self) -> bool {
        self.flag("hardlinks", true)
    }

    /// Keep no copy of identical duplicates (only the record in the catalogue).
    pub fn skip_identical(&self) -> bool {
        self.flag("skip_identical", false)
    }

    /// Rename imported files after their capture date.
    pub fn rename(&self) -> bool {
        self.flag("rename", false)
    }

    fn bucket(&self, date: Option<&str>, camera: Option<&str>) -> String {
        layout_bucket(&self.layout(), date, camera)
    }

    fn capture_date(&self, path: &Path, info: &MediaInfo) -> (Option<String>, String) {
        capture_date(path, info, &self.sidecars)
    }

    fn save_fingerprint(&self, sha: &str, info: &MediaInfo) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO fingerprints VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![sha, FINGERPRINT_VERSION, info.kind, info.width, info.height, to_db(info.phash),
                    to_db(info.dhash), info.detail, info.taken, info.subsec, info.camera, info.duration, info.pixel],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ catalogue

    fn seed_existing(&mut self) -> Result<()> {
        let count: i64 = self.db.query_row("SELECT COUNT(*) FROM known", [], |row| row.get(0))?;
        if count > 0 {
            return Ok(());
        }
        let legacy = self.library.join("_gestion_photos").join("catalogue.sqlite");
        if legacy.is_file() {
            let rows: Result<Vec<(String, i64, String, Option<String>, Option<String>)>> = (|| {
                let old = Connection::open(&legacy)?;
                let mut statement = old.prepare(
                    "SELECT sha,size,destination,date,date_source FROM files WHERE kind='media'
                     AND state IN ('copied','moved') AND destination LIKE 'dedup/%'",
                )?;
                let rows = statement
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })();
            if let Ok(rows) = rows {
                let kept: Vec<_> = rows.into_iter().filter(|row| self.lib(&row.2).is_file()).collect();
                for (sha, size, destination, date, source) in &kept {
                    self.db.execute(
                        "INSERT OR IGNORE INTO known(sha,size,canonical,capture_date,date_source,master)
                         VALUES(?,?,?,?,?,1)",
                        params![sha, size, destination, date, source],
                    )?;
                }
                if !kept.is_empty() {
                    self.emit("catalogue", kept.len(), kept.len(),
                              &format!("Existing catalogue taken over: {} unique items.", kept.len()))?;
                    return Ok(());
                }
            }
        }
        let existing = sorted_casefold(iter_media(&self.library.join("dedup"), &[], Extensions::Media));
        let results = parallel(&self.control.clone(), &mut self.errors, &existing, self.workers, "catalogue",
                               |p| file_name(p), |path| {
            Ok((sha256(path)?, util::stat(path)?.size, media_info(path)))
        })?;
        let transaction = self.db.unchecked_transaction()?;
        for (path, result) in existing.iter().zip(results) {
            let Some((digest, size, info)) = result else { continue };
            let (date, source) = self.capture_date(path, &info);
            let changed = self.db.execute(
                "INSERT OR IGNORE INTO known(sha,size,canonical,capture_date,date_source,master) VALUES(?,?,?,?,?,1)",
                params![digest, size, self.rel(path), date, source],
            )?;
            if changed > 0 {
                self.save_fingerprint(&digest, &info)?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    fn prepare_index(&mut self) -> Result<()> {
        type Row = (String, u64, String, Option<String>, Option<String>, Option<MediaInfo>);
        let rows: Vec<Row> = {
            let mut statement = self.db.prepare(
                "SELECT k.sha, k.size, k.canonical, k.capture_date, k.date_source,
                        f.sha, f.kind, f.width, f.height, f.phash, f.dhash, f.detail,
                        f.taken, f.subsec, f.camera, f.duration, f.pixel
                 FROM known k LEFT JOIN fingerprints f ON f.sha = k.sha AND f.algo = ?
                 WHERE k.master = 1",
            )?;
            let rows = statement
                .query_map([FINGERPRINT_VERSION], |r| {
                    let fingerprint: Option<String> = r.get(5)?;
                    let info = match fingerprint {
                        Some(_) => Some(MediaInfo {
                            kind: r.get::<_, Option<String>>(6)?.unwrap_or_else(|| "unknown".into()),
                            width: r.get::<_, Option<u32>>(7)?.unwrap_or(0),
                            height: r.get::<_, Option<u32>>(8)?.unwrap_or(0),
                            phash: from_db(r.get(9)?),
                            dhash: from_db(r.get(10)?),
                            detail: r.get::<_, Option<f64>>(11)?.unwrap_or(0.0),
                            taken: r.get(12)?,
                            subsec: r.get(13)?,
                            camera: r.get(14)?,
                            duration: r.get(15)?,
                            pixel: r.get(16)?,
                            ..MediaInfo::default()
                        }),
                        None => None,
                    };
                    Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get(2)?, r.get(3)?, r.get(4)?, info))
                })?
                .collect::<rusqlite::Result<_>>()?;
            rows
        };
        let missing: Vec<&Row> = rows.iter().filter(|row| row.5.is_none()).collect();
        let mut computed: HashMap<String, MediaInfo> = HashMap::new();
        if !missing.is_empty() {
            let paths: Vec<PathBuf> = missing.iter().map(|row| self.lib(&row.2)).collect();
            let infos = parallel(&self.control.clone(), &mut self.errors, &paths, self.workers, "fingerprints",
                                 |p| file_name(p), |path| Ok(path.is_file().then(|| media_info(path))))?;
            let transaction = self.db.unchecked_transaction()?;
            for (row, info) in missing.iter().zip(infos) {
                if let Some(Some(info)) = info {
                    self.save_fingerprint(&row.0, &info)?;
                    computed.insert(row.0.clone(), info);
                }
            }
            transaction.commit()?;
        }
        let mut index = SimilarityIndex::default();
        self.exclusions = self
            .db
            .prepare("SELECT sha_a, sha_b FROM exclusions")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (sha, size, canonical, date, date_source, info) in rows {
            let info = info.or_else(|| computed.remove(&sha));
            if let Some(info) = info {
                index.add(Entry { sha, path: canonical, size, date, date_source, info });
            }
        }
        self.index = Some(index);
        Ok(())
    }

    fn known(&mut self, sha: &str) -> Result<Option<Known>> {
        let row = self
            .db
            .query_row("SELECT canonical, capture_date, master FROM known WHERE sha=?", [sha], |r| {
                Ok(Known { canonical: r.get(0)?, capture_date: r.get(1)?, master: r.get(2)? })
            })
            .optional()?;
        match row {
            Some(row) if self.lib(&row.canonical).is_file() => Ok(Some(row)),
            Some(_) => {
                // The reference copy was deleted or moved by hand: forget it.
                self.db.execute("DELETE FROM known WHERE sha=?", [sha])?;
                if let Some(index) = self.index.as_mut() {
                    index.remove(sha);
                }
                Ok(None)
            }
            None => Ok(None),
        }
    }

    // ------------------------------------------------------------------ archives

    fn extract_archives(&mut self, source: &Path) -> Result<Vec<PathBuf>> {
        let mut roots = Vec::new();
        let archives = sorted_casefold(iter_media(source, &self.excluded, Extensions::Zip));
        for (index, archive) in archives.iter().enumerate() {
            self.emit("archives", index + 1, archives.len(), &format!("Reading {}", file_name(archive)))?;
            if let Some(limit) = self.max_archive_bytes {
                let size = util::stat(archive).map(|s| s.size).unwrap_or(0);
                if size > limit {
                    self.error(archive, format!(
                        "{} archive not read by the automatic import: run \"Scan and sort\" to import it",
                        size_text(size)));
                    continue;
                }
            }
            match self.extract_archive(archive) {
                Ok(Some(folder)) => {
                    self.run_archives.push(archive.clone());
                    roots.push(folder);
                }
                Ok(None) => {}
                Err(error) if util::is_cancelled(&error) || util::fatal_in(&error) => return Err(error),
                Err(error) => self.error(archive, format!("archive skipped ({error:#})")),
            }
        }
        Ok(roots)
    }

    fn extract_archive(&mut self, archive: &Path) -> Result<Option<PathBuf>> {
        let stat = util::stat(archive)?;
        let source = util::path_string(archive);
        let previous = self
            .db
            .query_row(
                "SELECT size,mtime_ns,sha,extraction,incomplete,imported,declined FROM archives WHERE source=?",
                [&source],
                |r| {
                    Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?))
                },
            )
            .optional()?;
        let same_version = previous
            .as_ref()
            .is_some_and(|p| p.0 == Some(stat.size as i64) && p.1 == Some(stat.mtime_ns));
        self.declined = same_version && previous.as_ref().is_some_and(|p| p.6 != 0);
        if let Some(previous) = previous.as_ref().filter(|_| same_version) {
            if previous.5 != 0 {
                return Ok(None); // already fully imported
            }
            if previous.4 == 0 {
                if let Some(extraction) = &previous.3 {
                    let folder = self.lib(extraction);
                    if folder.exists() {
                        return Ok(Some(folder));
                    }
                }
            }
        }
        let digest = match previous.as_ref().filter(|_| same_version).and_then(|p| p.2.clone()) {
            Some(digest) => digest,
            None => Self::archive_digest(archive, stat.size)?,
        };
        let folder = self
            .control_dir
            .join("extracted-archives")
            .join(format!("{}__{}", media::archive_stem(archive), &digest[..12.min(digest.len())]));
        let (skipped, declined) = match media::archive_kind(archive) {
            Some(media::ArchiveKind::Zip) | None => self.extract_zip(archive, &folder)?,
            Some(kind) => (self.extract_tar(archive, &folder, &digest, kind)?, 0),
        };
        let relative = self.rel(&folder);
        self.db.execute(
            "INSERT OR REPLACE INTO archives(source,size,mtime_ns,sha,extraction,incomplete,imported,declined)
             VALUES(?,?,?,?,?,?,0,?)",
            params![source, stat.size as i64, stat.mtime_ns, digest, relative, i64::from(skipped > 0), declined],
        )?;
        Ok(folder.exists().then_some(folder))
    }

    /// Identifier of an archive. Above 1 GB, the digest covers the size and the first and last MB: rereading
    /// 50 GB in full just to name the extraction folder was a waste of disk wear.
    fn archive_digest(archive: &Path, size: u64) -> Result<String> {
        const QUICK_ABOVE: u64 = 1024 * 1024 * 1024;
        const SAMPLE: u64 = 1024 * 1024;
        if size < QUICK_ABOVE {
            return Ok(sha256(archive)?);
        }
        use std::io::Seek;
        let mut file = fs::File::open(archive)?;
        let mut digest = Sha256::new();
        digest.update(size.to_le_bytes());
        let mut buffer = vec![0u8; SAMPLE as usize];
        file.read_exact(&mut buffer)?;
        digest.update(&buffer);
        file.seek(std::io::SeekFrom::Start(size - SAMPLE))?;
        file.read_exact(&mut buffer)?;
        digest.update(&buffer);
        Ok(format!("quick-{}", hex::encode(digest.finalize())))
    }

    /// Safe extraction path of an archive member, or None (absolute path, drive, "..", outside the folder).
    fn safe_target(folder: &Path, name: &str) -> Option<PathBuf> {
        let member = name.replace('\\', "/");
        let member = member.trim_start_matches("./");
        let parts: Vec<&str> = member.split('/').collect();
        let target = join_posix(folder, member);
        let drive = parts.first().is_some_and(|p| p.len() >= 2 && p.as_bytes()[1] == b':');
        let root = norm(folder);
        let unsafe_path = member.starts_with('/') || drive || parts.contains(&"..")
            || !norm(&target).starts_with(&format!("{root}{}", std::path::MAIN_SEPARATOR));
        (!unsafe_path).then_some(target)
    }

    fn wanted_member(name: &str) -> bool {
        let extension = suffix_lower(Path::new(name));
        media::is_media_ext(&extension) || extension == ".json"
    }

    /// A tar archive (often .tgz from Google Takeout) is read in one go: media files and their JSON are
    /// extracted in a single pass. Returns the number of files not extracted.
    fn extract_tar(&mut self, archive: &Path, folder: &Path, digest: &str, kind: media::ArchiveKind)
                   -> Result<usize> {
        // Photos barely compress: the archive size estimates the extracted size.
        let size = util::stat(archive)?.size;
        let free = util::disk_usage(&self.library).free;
        let margin = 200 * 1000 * 1000;
        if free > 0 && size + margin > free {
            return Err(anyhow!(
                "Not enough disk space to read {}: about {} is needed, {} is left.",
                file_name(archive), size_text(size), size_text(free)));
        }
        let file = std::io::BufReader::with_capacity(1024 * 1024, util::Throttled(fs::File::open(archive)?));
        let reader: Box<dyn Read> = match kind {
            media::ArchiveKind::TarGz => Box::new(flate2::read::MultiGzDecoder::new(file)),
            _ => Box::new(file),
        };
        let mut package = tar::Archive::new(reader);
        let (mut skipped, mut extracted, mut only_media) = (0usize, 0usize, true);
        let label = file_name(archive);
        let mut seen: HashSet<String> = HashSet::new();
        let entries = package.entries()?;
        for entry in entries {
            let mut entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    // Truncated or damaged archive: what was extracted stays usable, the rest is missing.
                    self.error(archive, format!("archive unreadable past this point ({error})"));
                    skipped += 1;
                    only_media = false;
                    break;
                }
            };
            let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            let kind = entry.header().entry_type();
            let hidden = posix_name(name.trim_end_matches('/')).starts_with('.');
            if kind.is_dir() {
                continue;
            }
            if !Self::wanted_member(&name) {
                only_media &= hidden || matches!(kind, tar::EntryType::XGlobalHeader | tar::EntryType::XHeader);
                continue;
            }
            // A member that is not extracted makes the archive incomplete: it will never be deleted.
            if !kind.is_file() {
                self.error(archive, format!("unsafe path skipped: {name}")); // symbolic or hard links
                skipped += 1;
                only_media = false;
                continue;
            }
            let Some(target) = Self::safe_target(folder, &name) else {
                self.error(archive, format!("unsafe path skipped: {name}"));
                skipped += 1;
                only_media = false;
                continue;
            };
            if !seen.insert(norm(&target)) {
                self.error(archive, format!("{name} appears twice in the archive: second copy skipped"));
                skipped += 1;
                only_media = false;
                continue;
            }
            let expected = entry.header().size().unwrap_or(0);
            let outcome = (|| -> Result<()> {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                if target.is_file() && util::stat(&target)?.size == expected {
                    return Ok(()); // already extracted during an interrupted import
                }
                let temporary = util::with_added_suffix(&target, ".partial");
                let copied = (|| -> Result<()> {
                    let mut outgoing = fs::File::create(&temporary)?;
                    util::copy_gently(&mut entry, &mut outgoing)?;
                    Ok(())
                })();
                if let Err(error) = copied {
                    util::remove_file_quiet(&temporary);
                    return Err(error);
                }
                util::replace(&temporary, &target)?;
                Ok(())
            })();
            match outcome {
                Ok(()) => extracted += 1,
                Err(error) if util::fatal_in(&error) => return Err(error),
                Err(error) => {
                    self.error(archive, format!("{name} skipped ({error:#})"));
                    skipped += 1;
                }
            }
            if extracted % 50 == 1 {
                self.emit("archives", extracted, 0, &format!("Reading {label}: {}", posix_name(&name)))?;
            }
        }
        // The tar format stops before the end of the gzip stream: read to the end so the checksum (CRC32) is
        // verified. Without this, a damaged archive would yield corrupt photos with no error.
        if skipped == 0 {
            let mut rest = package.into_inner();
            if let Err(error) = std::io::copy(&mut rest, &mut std::io::sink()) {
                self.error(archive, format!("damaged archive (checksum): {error}"));
                skipped += 1;
                only_media = false;
            }
        }
        // Reading a whole .tgz of tens of GB just to know whether it can be deleted would take too long: the
        // answer is kept in the catalogue.
        self.set_setting(&format!("archive_only_media:{digest}"), if only_media { "1" } else { "0" })?;
        Ok(skipped)
    }

    /// Extracts a ZIP (encrypted or not). Returns (files not extracted, password declined).
    fn extract_zip(&mut self, archive: &Path, folder: &Path) -> Result<(usize, i64)> {
        let root = norm(folder);
        let folder = folder.to_path_buf();
        let mut package = zip::ZipArchive::new(fs::File::open(archive)?)?;
        let mut encrypted: Vec<(usize, PathBuf, String)> = Vec::new();
        let mut skipped = 0;
        let mut seen: HashSet<String> = HashSet::new();
        for number in 0..package.len() {
            let (name, is_dir, is_encrypted, mode) = {
                let entry = package.by_index_raw(number)?;
                (entry.name().to_string(), entry.is_dir(), entry.encrypted(), entry.unix_mode())
            };
            let extension = suffix_lower(Path::new(&name));
            if is_dir || !(media::is_media_ext(&extension) || extension == ".json") {
                continue;
            }
            let member = name.replace('\\', "/");
            let parts: Vec<&str> = member.split('/').collect();
            let target = join_posix(&folder, &member);
            let drive = parts.first().is_some_and(|p| p.len() >= 2 && p.as_bytes()[1] == b':');
            let link = mode.is_some_and(|m| m & 0o170000 == 0o120000);
            if member.starts_with('/') || drive || parts.contains(&"..") || link
                || !norm(&target).starts_with(&format!("{root}{}", std::path::MAIN_SEPARATOR))
            {
                self.error(archive, format!("unsafe path skipped: {name}"));
                skipped += 1; // incomplete archive: never deleted
                continue;
            }
            if !seen.insert(norm(&target)) {
                self.error(archive, format!("{name} appears twice in the archive: second copy skipped"));
                skipped += 1;
                continue;
            }
            if is_encrypted {
                encrypted.push((number, target, name));
                continue;
            }
            if !self.extract_member(archive, &mut package, number, &name, &target, None)? {
                skipped += 1;
            }
        }
        let mut declined = 0;
        if !encrypted.is_empty() {
            match self.zip_password(archive, &mut package, encrypted[0].0)? {
                None => {
                    declined = 1;
                    self.error(archive, format!(
                        "{} password-protected file(s) skipped. Unknown password: it will no longer be asked for \
                         this archive (Tools → Retry protected archives).",
                        encrypted.len()));
                    skipped += encrypted.len();
                }
                Some(password) => {
                    for (number, target, name) in &encrypted {
                        if !self.extract_member(archive, &mut package, *number, name, target, Some(&password))? {
                            skipped += 1;
                        }
                    }
                }
            }
        }
        Ok((skipped, declined))
    }

    fn extract_member(&mut self, archive: &Path, package: &mut zip::ZipArchive<fs::File>, number: usize,
                      name: &str, target: &Path, password: Option<&[u8]>) -> Result<bool> {
        let outcome = (|| -> Result<()> {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let expected = package.by_index_raw(number)?.size();
            if target.is_file() && util::stat(target)?.size == expected {
                return Ok(());
            }
            let temporary = util::with_added_suffix(target, ".partial");
            let copied = (|| -> Result<()> {
                let mut incoming = match password {
                    Some(password) => package.by_index_decrypt(number, password)?,
                    None => package.by_index(number)?,
                };
                let mut outgoing = fs::File::create(&temporary)?;
                util::copy_gently(&mut incoming, &mut outgoing)?;
                Ok(())
            })();
            if let Err(error) = copied {
                util::remove_file_quiet(&temporary);
                return Err(error);
            }
            util::replace(&temporary, target)?;
            Ok(())
        })();
        match outcome {
            Ok(()) => Ok(true),
            Err(error) if util::fatal_in(&error) => Err(error),
            Err(error) => {
                self.error(archive, format!("{name} skipped ({error:#})"));
                Ok(false)
            }
        }
    }

    fn zip_password(&mut self, archive: &Path, package: &mut zip::ZipArchive<fs::File>, sample: usize)
                    -> Result<Option<Vec<u8>>> {
        // The built-in check (AES: 2 bytes, ZipCrypto: 1 byte) plus the start of the data is enough; reading
        // a whole multi-GB file took minutes before the password was saved.
        let works = |package: &mut zip::ZipArchive<fs::File>, password: &[u8]| -> bool {
            match package.by_index_decrypt(sample, password) {
                Ok(mut stream) => {
                    let mut buffer = vec![0u8; 1024 * 1024];
                    let mut total = 0;
                    loop {
                        match stream.read(&mut buffer[total..]) {
                            Ok(0) => return true,
                            Ok(read) => {
                                total += read;
                                if total >= buffer.len() {
                                    return true;
                                }
                            }
                            Err(_) => return false,
                        }
                    }
                }
                Err(_) => false,
            }
        };
        let known: Vec<String> = self.zip_passwords.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for password in known {
            if works(package, password.as_bytes()) {
                return Ok(Some(password.into_bytes()));
            }
        }
        let Some(provider) = self.password_provider.clone() else { return Ok(None) };
        if self.declined {
            return Ok(None);
        }
        for attempt in 0..3 {
            let Some(answer) = provider(archive, attempt > 0).filter(|a| !a.is_empty()) else { return Ok(None) };
            if works(package, answer.as_bytes()) {
                self.zip_passwords.lock().unwrap_or_else(|e| e.into_inner()).push(answer.clone());
                self.remember_password(&answer)?;
                return Ok(Some(answer.into_bytes()));
            }
        }
        Ok(None)
    }

    /// Groups the pairs resolved from now on into a single batch (undoable at once); None: one batch per pair.
    pub fn set_batch(&mut self, batch: Option<String>) {
        self.batch = batch;
    }

    pub fn remember_password(&self, password: &str) -> Result<()> {
        self.db.execute("INSERT OR IGNORE INTO zip_passwords VALUES(?,?)", params![password, now()])?;
        Ok(())
    }

    /// Archives whose password was declined will be asked for again on the next import.
    pub fn retry_protected_archives(&self) -> Result<i64> {
        let count = self.db.query_row("SELECT COUNT(*) FROM archives WHERE declined=1", [], |r| r.get(0))?;
        self.db.execute("UPDATE archives SET declined=0", [])?;
        Ok(count)
    }

    pub fn forget_passwords(&self) -> Result<i64> {
        let count = self.db.query_row("SELECT COUNT(*) FROM zip_passwords", [], |r| r.get(0))?;
        self.db.execute("DELETE FROM zip_passwords", [])?;
        self.zip_passwords.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Ok(count)
    }

    // ------------------------------------------------------------------ copying

    fn already_imported(&self, path: &Path, stat: &Stat) -> Result<bool> {
        let row: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT destination, status FROM imports
                 WHERE source=? AND size=? AND mtime_ns=? AND status IN ('copied','purged')",
                params![util::path_string(path), stat.size as i64, stat.mtime_ns],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        // "purged": duplicate deliberately deleted from duplicates, must not be imported again.
        Ok(row.is_some_and(|(destination, status)| status == "purged" || self.lib(&destination).is_file()))
    }

    fn unique_destination(&self, kind: &str, bucket: &str, path: &Path, digest: &str, stem: Option<&str>)
                          -> Result<PathBuf> {
        let folder = join_posix(&self.library.join(kind), bucket);
        if !self.dry_run {
            fs::create_dir_all(&folder)?;
        }
        let mut stem = match stem {
            Some(stem) if self.rename() => stem.to_string(),
            _ => util::stem(path),
        };
        while stem.len() > 170 {
            stem.pop();
        }
        let suffix = suffix_lower(path);
        let mut destination = folder.join(format!("{stem}{suffix}"));
        let mut number = 0;
        while destination.exists() || util::with_added_suffix(&destination, ".partial-copy").exists() {
            number += 1;
            destination = folder.join(format!("{stem}__{}_{number}{suffix}", &digest[..12.min(digest.len())]));
        }
        Ok(destination)
    }

    /// Verified copy: digest recomputed during the copy, source file unchanged, atomic replacement.
    pub fn copy_verified(source: &Path, destination: &Path, expected: &str) -> Result<()> {
        let temporary = util::with_added_suffix(destination, ".partial-copy");
        let mut incoming = fs::File::open(source)
            .map_err(|e| SourceError(format!("cannot read ({e})")))?;
        util::advise_sequential(&incoming);
        let before = incoming.metadata().map(|m| (m.len(), util::mtime_ns(&m)))
            .map_err(|e| SourceError(format!("cannot read ({e})")))?;
        let result = (|| -> Result<()> {
            let mut outgoing = fs::File::create(&temporary)?;
            let mut digest = Sha256::new();
            let mut buffer = vec![0u8; 1024 * 1024];
            let mut unsynced = 0usize;
            loop {
                let read = incoming.read(&mut buffer).map_err(|e| SourceError(format!("cannot read ({e})")))?;
                if read == 0 {
                    break;
                }
                util::throttle(read);
                outgoing.write_all(&buffer[..read])?;
                digest.update(&buffer[..read]);
                unsynced += read;
                if unsynced as u64 >= util::SYNC_EVERY {
                    outgoing.sync_data()?; // in steps: no big block to write at once
                    util::drop_cache(&outgoing);
                    unsynced = 0;
                }
            }
            outgoing.flush()?;
            // No fsync per file (one flush per photo wore out the SSD): the file system is synced once at the
            // end of the import and before any source is deleted.
            util::drop_cache(&incoming);
            let after = fs::metadata(source)
                .map_err(|e| SourceError(format!("file vanished during the copy ({e})")))?;
            if hex::encode(digest.finalize()) != expected || before != (after.len(), util::mtime_ns(&after)) {
                return Err(SourceError("the file changed during the copy".into()).into());
            }
            Ok(())
        })();
        if let Err(error) = result {
            util::remove_file_quiet(&temporary);
            return Err(error);
        }
        util::copy_stat(source, &temporary); // exFAT, network shares...: ignored if refused
        util::replace(&temporary, destination)?;
        Ok(())
    }

    /// Hard link to an identical file; false if the file system refuses it.
    fn link(target: &Path, destination: &Path, size: u64) -> bool {
        if fs::hard_link(target, destination).is_err() {
            return false;
        }
        if util::stat(destination).map(|s| s.size).ok() != Some(size) {
            util::remove_file_quiet(destination);
            return false;
        }
        true
    }

    fn copy_sidecar(&mut self, source: &Path, media_destination: &Path) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        let Some(sidecar) = self.sidecars.find(source).into_iter().next() else { return Ok(()) };
        let outcome = (|| -> std::io::Result<()> {
            let name = file_name(media_destination);
            let existing: Vec<PathBuf> = util::sidecars_of(media_destination)
                .into_iter()
                .filter(|p| file_name(p).ends_with(".supplemental-metadata.json"))
                .collect();
            if !existing.is_empty() {
                let size = util::stat(&sidecar)?.size;
                let digest = sha256(&sidecar)?;
                for item in &existing {
                    if util::stat(item)?.size == size && sha256(item)? == digest {
                        return Ok(());
                    }
                }
            }
            let mut destination = util::with_name(media_destination, &format!("{name}.supplemental-metadata.json"));
            let mut number = 0;
            while destination.exists() {
                number += 1;
                destination = util::with_name(media_destination, &format!("{name}.{number}.supplemental-metadata.json"));
            }
            util::copy2(&sidecar, &destination)?;
            Ok(())
        })();
        if let Err(error) = outcome {
            if util::is_fatal_io(&error) {
                return Err(error.into());
            }
            self.error(&sidecar, format!("Google metadata not copied ({error})"));
        }
        Ok(())
    }

    /// Record of a file processed without a copy (identical duplicate not kept, rejected photo).
    fn record_without_copy(&self, member: &Path, stat: &Stat, digest: &str, destination: &str, reason: &str)
                           -> Result<()> {
        let source = util::path_string(member);
        self.db.execute("DELETE FROM imports WHERE source=? AND size=? AND mtime_ns=?",
                        params![source, stat.size as i64, stat.mtime_ns])?;
        self.db.execute(
            "INSERT INTO imports(source,size,mtime_ns,sha,destination,status,imported_at,reason)
             VALUES(?,?,?,?,?,'purged',?,?)",
            params![source, stat.size as i64, stat.mtime_ns, digest, destination, now(), reason],
        )?;
        Ok(())
    }

    /// same_as: library file with strictly identical content (a link or a skip is possible).
    #[allow(clippy::too_many_arguments)]
    fn copy_member(&mut self, member: &Path, stat: &Stat, kind: &str, bucket: &str, digest: &str,
                   reason: Option<&str>, same_as: Option<&str>, stem: Option<&str>) -> Result<Option<String>> {
        let linkable = same_as.is_some_and(|s| self.lib(s).is_file());
        if linkable && self.skip_identical() && kind == "duplicates" {
            self.saved_bytes += stat.size;
            let same_as = same_as.unwrap();
            self.record_without_copy(member, stat, digest, same_as, reason.unwrap_or(MATCH_IDENTICAL))?;
            return Ok(Some(same_as.to_string()));
        }
        let destination = self.unique_destination(kind, bucket, member, digest, stem)?;
        let relative = self.rel(&destination);
        if self.dry_run {
            if linkable && self.hardlinks() {
                self.saved_bytes += stat.size;
            } else {
                self.needed_bytes += stat.size;
            }
            return Ok(Some(relative));
        }
        let source = util::path_string(member);
        // An old row (copy deleted by hand) would block the UNIQUE constraint.
        self.db.execute("DELETE FROM imports WHERE source=? AND size=? AND mtime_ns=?",
                        params![source, stat.size as i64, stat.mtime_ns])?;
        self.db.execute(
            "INSERT INTO imports(source,size,mtime_ns,sha,destination,status,reason) VALUES(?,?,?,?,?,'planned',?)",
            params![source, stat.size as i64, stat.mtime_ns, digest, relative, reason],
        )?;
        let id = self.db.last_insert_rowid();
        let linked = linkable && self.hardlinks() && Self::link(&self.lib(same_as.unwrap()), &destination, stat.size);
        // File extracted from an archive (internal folder, deleted afterwards, same disk): a link is enough.
        // Copying 50 GB of a Takeout only to delete the original right after doubled the reads and writes.
        let extracted = !linked && inside(member, &self.control_dir.join("extracted-archives"))
            && Self::link(member, &destination, stat.size);
        if linked {
            self.saved_bytes += stat.size;
        } else if extracted {
        } else if let Err(error) = Self::copy_verified(member, &destination, digest) {
            if error.downcast_ref::<SourceError>().is_some() {
                self.db.execute("DELETE FROM imports WHERE id=?", [id])?;
                self.error(member, error);
                return Ok(None);
            }
            return Err(error);
        }
        self.copy_sidecar(member, &destination)?;
        self.db.execute("UPDATE imports SET status='copied',imported_at=? WHERE id=?", params![now(), id])?;
        Ok(Some(relative))
    }

    fn resume_planned(&mut self) -> Result<()> {
        let rows: Vec<(i64, String, i64, String, String)> = self
            .db
            .prepare("SELECT id,source,size,sha,destination FROM imports WHERE status='planned'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, source, size, digest, destination) in rows {
            let (src, dst) = (PathBuf::from(&source), self.lib(&destination));
            util::remove_file_quiet(&util::with_added_suffix(&dst, ".partial-copy"));
            let outcome = (|| -> Result<()> {
                if dst.is_file() && util::stat(&dst)?.size == size as u64 && sha256(&dst)? == digest {
                    return Ok(());
                }
                if src.is_file() {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    return Self::copy_verified(&src, &dst, &digest);
                }
                Err(SourceError("source missing".into()).into())
            })();
            if let Err(error) = outcome {
                if error.downcast_ref::<SourceError>().is_none() {
                    // Disk full or read-only: stop. Otherwise a broken row must not block every later import:
                    // it will be retried next time.
                    if util::fatal_in(&error) {
                        return Err(error);
                    }
                    self.error(&src, format!("resume postponed ({error:#})"));
                    continue;
                }
                self.db.execute("DELETE FROM imports WHERE id=?", [id])?;
                self.error(&src, format!("resume abandoned ({error})"));
                continue;
            }
            self.db.execute("UPDATE imports SET status='copied',imported_at=? WHERE id=?", params![now(), id])?;
            self.copy_sidecar(&src, &dst)?;
            if destination.split('/').next() == Some("dedup") {
                let (date, source_name) = self.capture_date(&dst, &media_info(&dst));
                self.db.execute(
                    "INSERT OR IGNORE INTO known(sha,size,canonical,capture_date,date_source,master)
                     VALUES(?,?,?,?,?,1)",
                    params![digest, size, destination, date, source_name],
                )?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ near-duplicates

    fn cached_pixel(&mut self, entry: &mut Entry) -> Result<Option<String>> {
        if entry.info.pixel.is_none() {
            let pixel = pixel_digest(&self.lib(&entry.path)).unwrap_or_default();
            entry.info.pixel = Some(pixel.clone());
            if let Some(index) = self.index.as_mut() {
                index.set_pixel(&entry.sha, &pixel);
            }
            self.db.execute("UPDATE fingerprints SET pixel=? WHERE sha=?", params![pixel, entry.sha])?;
        }
        Ok(entry.info.pixel.clone().filter(|p| !p.is_empty()))
    }

    fn compare(&mut self, path: &Path, info: &mut MediaInfo, entry: &mut Entry) -> Result<Option<&'static str>> {
        let other = entry.info.clone();
        if info.kind != other.kind {
            return Ok(None);
        }
        let canonical = self.lib(&entry.path);
        if !canonical.is_file() {
            return Ok(None);
        }
        let t = self.thresholds;
        if info.kind == "video" {
            if video_match(info, &other) {
                return Ok(Some("metadata"));
            }
            // Same frame at 10% of the video, same duration: recompressed or resized video.
            if let (Some(_), Some(_), Some(da), Some(db)) = (info.phash, other.phash, info.duration, other.duration) {
                if da != 0.0 && db != 0.0
                    && (da - db).abs() <= 1f64.max(0.02 * da.max(db))
                    && info.detail.min(other.detail) >= MIN_DETAIL
                    && hamming(info.phash, other.phash) <= t.visual_dp + 2
                    && hamming(info.dhash, other.dhash) <= t.visual_dd + 2
                    && (info.width == 0 || other.width == 0 || aspect_close(info, &other, 0.03))
                {
                    return Ok(Some("visual"));
                }
            }
            return Ok(None);
        }
        if !aspect_close(info, &other, t.aspect) {
            return Ok(None);
        }
        let dp = hamming(info.phash, other.phash);
        let dd = hamming(info.dhash, other.dhash);
        if (info.width, info.height) == (other.width, other.height) && dp <= t.pixel_dp {
            if info.pixel.is_none() {
                info.pixel = Some(pixel_digest(path).unwrap_or_default());
            }
            let mine = info.pixel.clone().filter(|p| !p.is_empty());
            if mine.is_some() && mine == self.cached_pixel(entry)? {
                return Ok(Some("pixels"));
            }
        }
        if let (Some(a), Some(b)) = (&info.camera, &other.camera) {
            if a != b {
                return Ok(None);
            }
        }
        if let (Some(a), Some(b)) = (&info.taken, &other.taken) {
            if a != b {
                return Ok(None); // different shots
            }
            let both_subsec = info.subsec.is_some() && other.subsec.is_some();
            if both_subsec && info.subsec != other.subsec {
                return Ok(None); // burst: same second, different image
            }
            let limit = if both_subsec { t.meta_limit_subsec } else { t.meta_limit };
            if dp > limit || dd > limit + 6 {
                return Ok(None);
            }
            let (mean, strong) = visual_difference(path, &canonical)?;
            return Ok((mean <= t.meta_mean && strong <= t.meta_strong).then_some("metadata"));
        }
        if info.detail.min(other.detail) < MIN_DETAIL || dp > t.visual_dp || dd > t.visual_dd {
            return Ok(None);
        }
        let (mean, strong) = visual_difference(path, &canonical)?;
        Ok((mean <= t.visual_mean && strong <= t.visual_strong).then_some("visual"))
    }

    fn excluded_pair(&self, a: &str, b: &str) -> bool {
        let key = if a <= b { (a.to_string(), b.to_string()) } else { (b.to_string(), a.to_string()) };
        self.exclusions.contains(&key)
    }

    fn find_match(&mut self, path: &Path, info: &mut MediaInfo, digest: Option<&str>)
                  -> Result<Option<(Entry, &'static str)>> {
        if info.kind != "image" && info.kind != "video" {
            return Ok(None);
        }
        let Some(index) = self.index.as_ref() else { return Ok(None) };
        let rank = |reason: &str| match reason {
            "pixels" => 0,
            "metadata" => 1,
            _ => 2,
        };
        let mut best: Option<(Entry, &'static str)> = None;
        for mut entry in index.candidates(info) {
            if let Some(digest) = digest {
                if entry.sha == digest || self.excluded_pair(digest, &entry.sha) {
                    continue;
                }
            }
            let reason = match self.compare(path, info, &mut entry) {
                Ok(reason) => reason,
                Err(error) if util::fatal_in(&error) => return Err(error),
                Err(_) => None,
            };
            if let Some(reason) = reason {
                if best.as_ref().is_none_or(|(_, current)| rank(reason) < rank(current)) {
                    best = Some((entry, reason));
                    if reason == "pixels" {
                        break;
                    }
                }
            }
        }
        Ok(best)
    }

    /// Is the new file a better version than the copy in dedup?
    fn better(info: &MediaInfo, size: u64, entry: &Entry) -> bool {
        let old = &entry.info;
        let (new_pixels, old_pixels) = (info.pixels() as f64, old.pixels() as f64);
        if new_pixels > old_pixels * 1.05 {
            return true;
        }
        if new_pixels * 1.05 < old_pixels {
            return false;
        }
        if info.taken.is_some() && old.taken.is_none() {
            return true; // the old copy had lost its metadata
        }
        if old.taken.is_some() && info.taken.is_none() {
            return false;
        }
        info.kind == "video" && size as f64 > entry.size as f64 * 1.25
    }

    /// Files the better version in dedup and moves the old one to duplicates.
    #[allow(clippy::too_many_arguments)]
    fn promote(&mut self, sha: &str, members: &[Member], info: &MediaInfo, date: Option<&str>, date_source: &str,
               entry: &Entry, reason: &str, stats: &mut Stats) -> Result<()> {
        let camera = info.camera.clone().or(entry.info.camera.clone());
        let bucket = self.bucket(date.or(entry.date.as_deref()), camera.as_deref());
        let stem = date_stem(info);
        let mut master = None;
        let mut remaining: Vec<Member> = members.to_vec();
        while master.is_none() && !remaining.is_empty() {
            let (member, stat) = remaining.remove(0);
            master = self.copy_member(&member, &stat, "dedup", &bucket, sha, None, None, stem.as_deref())?;
            stats.current += 1;
        }
        let Some(master) = master else { return Ok(()) };
        let old = self.lib(&entry.path);
        if self.dry_run {
            stats.promoted += 1;
            stats.reason(reason);
            stats.duplicates += 1 + remaining.len() as u64;
            stats.bytes += members.iter().map(|(_, s)| s.size).sum::<u64>();
            for (member, stat) in &remaining {
                self.copy_member(member, stat, "duplicates", &bucket, sha, Some(MATCH_IDENTICAL), Some(&master), None)?;
            }
            return Ok(());
        }
        let mut moved = None;
        let target_bucket = self.bucket(entry.date.as_deref(), entry.info.camera.as_deref());
        let outcome = (|| -> Result<String> {
            let target = self.unique_destination("duplicates", &target_bucket, &old, &entry.sha, None)?;
            util::replace(&old, &target)?;
            util::move_sidecars(&old, &target)?;
            Ok(self.rel(&target))
        })();
        match outcome {
            Ok(relative) => moved = Some(relative),
            Err(error) => self.error(&old, format!("old version left in dedup ({error:#})")),
        }
        if let Some(moved) = &moved {
            self.db.execute("UPDATE known SET master=0, canonical=? WHERE sha=?", params![master, entry.sha])?;
            self.db.execute("UPDATE known SET canonical=? WHERE canonical=?", params![master, entry.path])?;
            self.db.execute("UPDATE imports SET destination=?, reason=? WHERE destination=?",
                            params![moved, reason, entry.path])?;
            if let Some(index) = self.index.as_mut() {
                index.remove(&entry.sha);
            }
            self.record_pair(sha, &master, &entry.sha, moved, reason, "auto")?;
            stats.details.push(json!({"file": entry.path, "destination": moved, "reference": master,
                                      "reason": match_label(reason), "replaced_by_better_version": true}));
        }
        let size = members[0].1.size;
        let final_date = date.map(str::to_string).or(entry.date.clone());
        let final_source = if date.is_some() { Some(date_source.to_string()) } else { entry.date_source.clone() };
        self.db.execute(
            "INSERT OR REPLACE INTO known(sha,size,canonical,capture_date,date_source,master) VALUES(?,?,?,?,?,1)",
            params![sha, size as i64, master, final_date, final_source],
        )?;
        self.save_fingerprint(sha, info)?;
        if let Some(index) = self.index.as_mut() {
            index.add(Entry { sha: sha.into(), path: master.clone(), size, date: final_date, date_source: final_source,
                              info: info.clone() });
        }
        stats.promoted += 1;
        stats.reason(reason);
        stats.duplicates += 1;
        stats.bytes += size;
        for (member, stat) in &remaining {
            stats.current += 1;
            self.emit("copying", stats.current, stats.total, &format!("Copying: {}", file_name(member)))?;
            if self.copy_member(member, stat, "duplicates", &bucket, sha, Some(MATCH_IDENTICAL), Some(&master),
                                stem.as_deref())?.is_some() {
                stats.duplicates += 1;
                stats.reason(MATCH_IDENTICAL);
                stats.bytes += stat.size;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ import

    fn check_source(&self, source: &Path) -> Result<PathBuf> {
        let source = util::resolve(source);
        if !source.is_dir() {
            return Err(anyhow!("The source folder does not exist."));
        }
        if self.excluded.iter().any(|folder| inside(&source, folder)) {
            return Err(anyhow!("Choose a source folder outside dedup, duplicates and .cleanroom."));
        }
        Ok(source)
    }

    /// Deletes from the source the files whose copy in the library is verified.
    pub fn clean_sources(&mut self, source: &Path, permanent: bool) -> Result<Report> {
        let source = self.check_source(source)?;
        let _lock = self.lock()?;
        self.errors.clear();
        self.sidecars = Arc::new(SidecarFinder::new());
        let mut result = self.clean_sources_inner(&source, permanent)?;
        result["errors"] = self.take_errors();
        self.emit("done", 1, 1, &format!("Cleanup done: {} file(s) deleted.", result["deleted"]))?;
        Ok(result)
    }

    /// Dry-run import: same analysis, no file copied, catalogue untouched.
    pub fn simulate(&mut self, source: &Path) -> Result<Report> {
        self.process(source, false, false, false, true)
    }

    pub fn import(&mut self, source: &Path, delete_sources: bool, delete_zips: bool) -> Result<Report> {
        self.process(source, delete_sources, false, delete_zips, false)
    }

    pub fn process(&mut self, source: &Path, delete_sources: bool, permanent: bool, delete_zips: bool,
                   dry_run: bool) -> Result<Report> {
        let source = self.check_source(source)?;
        self.dry_run = dry_run;
        self.saved_bytes = 0;
        self.needed_bytes = 0;
        let mut real_db = None;
        if dry_run {
            // Every write goes to an in-memory copy of the catalogue, thrown away at the end.
            let mut memory = Connection::open_in_memory()?;
            {
                let backup = rusqlite::backup::Backup::new(&self.db, &mut memory)?;
                backup.run_to_completion(i32::MAX, Duration::ZERO, None)?;
            }
            real_db = Some(std::mem::replace(&mut self.db, memory));
        }
        let result = self.process_inner(&source, delete_sources, permanent, delete_zips);
        if let Some(db) = real_db {
            self.db = db;
        }
        self.dry_run = false;
        result
    }

    fn process_inner(&mut self, source: &Path, delete_sources: bool, permanent: bool, delete_zips: bool)
                     -> Result<Report> {
        let started = now();
        let _lock = self.lock()?;
        self.errors.clear();
        self.sidecars = Arc::new(SidecarFinder::new());
        self.filters = None;
        if !self.dry_run {
            self.resume_planned()?;
        }
        self.seed_existing()?;
        if self.similar {
            self.prepare_index()?;
        }
        self.run_archives.clear();
        let mut roots = vec![source.to_path_buf()];
        if self.dry_run {
            // A dry run must not write anything: archives (sometimes tens of GB) are not extracted.
            let archives = iter_media(source, &self.excluded, Extensions::Zip);
            if !archives.is_empty() {
                self.errors.push(format!("{} archive(s) not simulated: their content will be read on the real import", archives.len()));
            }
        } else {
            roots.extend(self.extract_archives(source)?);
        }

        let mut paths = Vec::new();
        let mut seen = HashSet::new();
        for root in &roots {
            for path in sorted_casefold(iter_media(root, &self.excluded, Extensions::Media)) {
                if seen.insert(norm(&path)) {
                    paths.push(path);
                }
            }
        }

        let mut pending: Vec<Member> = Vec::new();
        let mut ignored = 0u64;
        for path in &paths {
            match util::stat(path) {
                Err(error) => self.error(path, error),
                Ok(stat) => {
                    if !self.wanted(path, &stat, source) {
                        ignored += 1;
                    } else if !self.already_imported(path, &stat)? {
                        pending.push((path.clone(), stat));
                    }
                }
            }
        }

        let digests = parallel(&self.control.clone(), &mut self.errors, &pending, self.workers.min(2),
                               "comparing", |item| file_name(&item.0), |item| Ok(sha256(&item.0)?))?;
        let mut order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<Member>> = HashMap::new();
        for (item, digest) in pending.iter().zip(digests) {
            if let Some(digest) = digest {
                if !groups.contains_key(&digest) {
                    order.push(digest.clone());
                }
                groups.entry(digest).or_default().push(item.clone());
            }
        }

        let rejected: HashSet<String> = self
            .db
            .prepare("SELECT sha FROM rejected")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut rejected_count = 0u64;
        for digest in order.iter().filter(|d| rejected.contains(*d)) {
            for (member, stat) in groups.remove(digest).unwrap_or_default() {
                rejected_count += 1;
                if !self.dry_run {
                    self.record_without_copy(&member, &stat, digest, "", "rejected")?;
                }
            }
        }
        order.retain(|d| groups.contains_key(d));

        let mut known: HashMap<String, Option<Known>> = HashMap::new();
        for digest in &order {
            let row = self.known(digest)?;
            known.insert(digest.clone(), row);
        }
        let mut new: Vec<String> = order.iter().filter(|d| known[*d].is_none()).cloned().collect();
        let representatives: Vec<PathBuf> = new.iter().map(|d| groups[d][0].0.clone()).collect();
        let infos = parallel(&self.control.clone(), &mut self.errors, &representatives, self.workers, "metadata",
                             |p| file_name(p), |p| Ok(media_info(p)))?;
        let mut infos: HashMap<String, MediaInfo> =
            new.iter().cloned().zip(infos.into_iter().map(|i| i.unwrap_or_else(MediaInfo::unknown))).collect();
        // Best versions first: they become the reference in dedup.
        new.sort_by_cached_key(|d| {
            let info = &infos[d];
            let first = &groups[d][0];
            (std::cmp::Reverse(info.pixels()), info.taken.is_none(),
             std::cmp::Reverse(if info.kind == "video" { first.1.size } else { 0 }),
             fold(&first.0.to_string_lossy()))
        });

        let mut stats = Stats { total: groups.values().map(Vec::len).sum(), ..Stats::default() };
        if !self.dry_run {
            self.check_space(&groups, &known)?;
        }

        let sequence: Vec<String> =
            order.iter().filter(|d| known[*d].is_some()).cloned().chain(new.iter().cloned()).collect();
        for digest in sequence {
            let members = groups[&digest].clone();
            if let Some(row) = known[&digest].clone() {
                let bucket = self.bucket(row.capture_date.as_deref(), None);
                let same_as = (row.master == 1).then_some(row.canonical.as_str());
                self.place_duplicates(&digest, &members, &bucket, MATCH_IDENTICAL, &mut stats, None, same_as, None)?;
                continue;
            }
            let mut info = infos.remove(&digest).unwrap_or_else(MediaInfo::unknown);
            let representative = members[0].0.clone();
            let (date, date_source) = self.capture_date(&representative, &info);
            let found = if self.similar { self.find_match(&representative, &mut info, Some(&digest))? } else { None };
            if let Some((entry, reason)) = found {
                if Self::better(&info, members[0].1.size, &entry) {
                    self.emit("copying", stats.current + 1, stats.total,
                              &format!("Better version: {}", file_name(&representative)))?;
                    self.promote(&digest, &members, &info, date.as_deref(), &date_source, &entry, reason, &mut stats)?;
                    continue;
                }
                let bucket = self.bucket(entry.date.as_deref(), entry.info.camera.as_deref());
                let stem = date_stem(&info);
                let placed = self.place_duplicates(&digest, &members, &bucket, reason, &mut stats, Some(&entry), None,
                                                   stem.as_deref())?;
                if placed {
                    self.db.execute(
                        "INSERT OR IGNORE INTO known(sha,size,canonical,capture_date,date_source,master)
                         VALUES(?,?,?,?,?,0)",
                        params![digest, members[0].1.size as i64, entry.path, entry.date, entry.date_source],
                    )?;
                }
                continue;
            }
            self.place_new(&digest, &members, &info, date.as_deref(), &date_source, &mut stats)?;
        }

        let mut reasons = serde_json::Map::new();
        for key in &stats.reason_order {
            reasons.insert(match_label(key).to_string(), json!(stats.reasons[key]));
        }
        let mut result = json!({
            "scanned": paths.len(), "processed": pending.len(),
            "unique": stats.unique, "duplicates": stats.duplicates,
            "promoted": stats.promoted, "bytes": stats.bytes, "rejected": rejected_count,
            "ignored": ignored, "saved_bytes": self.saved_bytes,
            "analysed_bytes": pending.iter().map(|(_, s)| s.size).sum::<u64>(),
            "reasons": reasons,
        });
        if self.dry_run {
            result["dry_run"] = json!(true);
            result["needed_bytes"] = json!(self.needed_bytes);
            result["free_bytes"] = json!(util::disk_usage(&self.library).free);
            result["errors"] = self.take_errors();
            self.emit("done", 1, 1, &format!(
                "Dry run: {} new items, {} duplicates, {} to copy.",
                stats.unique, stats.duplicates, size_text(self.needed_bytes)))?;
            return Ok(result);
        }
        let archives = self.finish_archives(source, delete_zips && !delete_sources, permanent)?;
        merge(&mut result, archives);
        if delete_sources {
            let cleaned = self.clean_sources_inner(source, permanent)?;
            merge(&mut result, cleaned);
        }
        result["errors"] = self.take_errors();
        if !pending.is_empty() {
            self.db.execute(
                "INSERT INTO import_runs(started,finished,source,unique_count,duplicates,rejected,bytes,saved_bytes,errors)
                 VALUES(?,?,?,?,?,?,?,?,?)",
                params![started, now(), util::path_string(source), stats.unique as i64, stats.duplicates as i64,
                        rejected_count as i64, stats.bytes as i64, self.saved_bytes as i64, self.errors.len() as i64],
            )?;
        }
        let mut report = result.clone();
        stats.details.truncate(2000);
        report["near_duplicates"] = json!(stats.details);
        report["date"] = json!(now());
        if let Ok(text) = serde_json::to_string_pretty(&report) {
            let _ = fs::write(self.control_dir.join("last-import.json"), text);
        }
        let mut summary = format!("Done: {} new items, {} duplicates", stats.unique, stats.duplicates);
        if !self.errors.is_empty() {
            summary += &format!(", {} warning(s)", self.errors.len());
        }
        self.emit("done", stats.total, stats.total, &(summary + "."))?;
        Ok(result)
    }

    pub fn import_filters(&self) -> ImportFilters {
        let patterns = self
            .setting("exclude_patterns")
            .unwrap_or_default()
            .split([';', '\n'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        let min_kb = self.setting("min_kb").and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0).max(0) as u64;
        ImportFilters {
            patterns,
            min_kb,
            photos: self.flag("import_photos", true),
            videos: self.flag("import_videos", true),
            raw: self.flag("import_raw", true),
        }
    }

    /// Import filters: excluded patterns, minimum image size, media types.
    fn wanted(&mut self, path: &Path, stat: &Stat, source: &Path) -> bool {
        if self.filters.is_none() {
            self.filters = Some(self.import_filters());
        }
        let filters = self.filters.as_ref().unwrap();
        if media::is_video(path) {
            if !filters.videos {
                return false;
            }
        } else if media::is_raw(path) {
            if !filters.raw {
                return false;
            }
        } else if !filters.photos || (filters.min_kb > 0 && stat.size < filters.min_kb * 1000) {
            return false;
        }
        if !filters.patterns.is_empty() {
            let parts: Vec<String> = match path.strip_prefix(source) {
                Ok(relative) => relative.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect(),
                Err(_) => {
                    let all: Vec<String> =
                        path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
                    all[all.len().saturating_sub(3)..].to_vec()
                }
            };
            for pattern in &filters.patterns {
                let lowered = fold(pattern);
                if parts.iter().any(|part| util::fnmatch(&fold(part), &lowered)) {
                    return false;
                }
            }
        }
        true
    }

    /// Refuses to start if the library disk does not have the space.
    fn check_space(&self, groups: &HashMap<String, Vec<Member>>, known: &HashMap<String, Option<Known>>)
                   -> Result<()> {
        let linkable = self.hardlinks() || self.skip_identical();
        let mut needed = 0u64;
        for (digest, members) in groups {
            let row = known.get(digest).cloned().flatten();
            let identical = row.as_ref().is_some_and(|r| r.master == 1);
            for (index, (_, stat)) in members.iter().enumerate() {
                if linkable && (identical || (row.is_none() && index > 0)) {
                    continue;
                }
                needed += stat.size;
            }
        }
        let free = util::disk_usage(&self.library).free;
        let margin = 200 * 1000 * 1000;
        if needed > 0 && needed + margin > free {
            return Err(anyhow!(
                "Not enough disk space: the import needs about {}, but only {} is left on the library disk. \
                 Free up some space (Tools → Storage) and try again.",
                size_text(needed), size_text(free)));
        }
        Ok(())
    }

    fn place_new(&mut self, digest: &str, members: &[Member], info: &MediaInfo, date: Option<&str>,
                 date_source: &str, stats: &mut Stats) -> Result<()> {
        let bucket = self.bucket(date, info.camera.as_deref());
        let stem = date_stem(info);
        let mut master: Option<String> = None;
        for (member, stat) in members {
            stats.current += 1;
            self.emit("copying", stats.current, stats.total, &format!("Copying: {}", file_name(member)))?;
            if master.is_none() {
                master = self.copy_member(member, stat, "dedup", &bucket, digest, None, None, stem.as_deref())?;
                if let Some(master) = &master {
                    self.db.execute(
                        "INSERT OR REPLACE INTO known(sha,size,canonical,capture_date,date_source,master)
                         VALUES(?,?,?,?,?,1)",
                        params![digest, stat.size as i64, master, date, date_source],
                    )?;
                    self.save_fingerprint(digest, info)?;
                    // In a dry run, the "reference" is the source file itself.
                    let reference = if self.dry_run { util::path_string(member) } else { master.clone() };
                    if let Some(index) = self.index.as_mut() {
                        index.add(Entry { sha: digest.into(), path: reference, size: stat.size,
                                          date: date.map(str::to_string), date_source: Some(date_source.into()),
                                          info: info.clone() });
                    }
                    stats.unique += 1;
                    stats.bytes += stat.size;
                }
            } else if self.copy_member(member, stat, "duplicates", &bucket, digest, Some(MATCH_IDENTICAL),
                                       master.as_deref(), stem.as_deref())?.is_some() {
                stats.duplicates += 1;
                stats.reason(MATCH_IDENTICAL);
                stats.bytes += stat.size;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn place_duplicates(&mut self, digest: &str, members: &[Member], bucket: &str, reason: &str, stats: &mut Stats,
                        reference: Option<&Entry>, same_as: Option<&str>, stem: Option<&str>) -> Result<bool> {
        let mut placed = false;
        for (member, stat) in members {
            stats.current += 1;
            self.emit("copying", stats.current, stats.total, &format!("Duplicate: {}", file_name(member)))?;
            let relative = self.copy_member(member, stat, "duplicates", bucket, digest, Some(reason), same_as, stem)?;
            if let Some(relative) = relative {
                placed = true;
                stats.duplicates += 1;
                stats.reason(reason);
                stats.bytes += stat.size;
                if let Some(reference) = reference {
                    if reason != MATCH_IDENTICAL && !self.dry_run {
                        self.record_pair(&reference.sha, &reference.path, digest, &relative, reason, "auto")?;
                        stats.details.push(json!({"file": util::path_string(member), "destination": relative,
                                                  "reference": reference.path, "reason": match_label(reason)}));
                    }
                }
            }
        }
        Ok(placed)
    }

    // ------------------------------------------------------------------ source cleanup

    fn imported_copy(&self, path: &Path, stat: &Stat, imported: &HashMap<(String, i64, i64), (String, String)>)
                     -> Option<(String, String)> {
        let row = imported.get(&(norm(path), stat.size as i64, stat.mtime_ns))?;
        self.lib(&row.1).is_file().then(|| row.clone())
    }

    fn imported_map(&self) -> Result<HashMap<(String, i64, i64), (String, String)>> {
        let mut imported = HashMap::new();
        let mut statement = self.db.prepare(
            "SELECT i.source, i.size, i.mtime_ns, i.sha, i.destination, i.status, k.canonical, k.master
             FROM imports i LEFT JOIN known k ON k.sha = i.sha WHERE i.status IN ('copied','purged')",
        )?;
        let rows = statement.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?,
                r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<i64>>(7)?))
        })?;
        for row in rows {
            let (source, size, mtime, digest, mut destination, status, canonical, master) = row?;
            if status == "purged" {
                // The copy in duplicates was emptied: the source can only be deleted if dedup holds exactly the
                // same content.
                match (master, canonical) {
                    (Some(1), Some(canonical)) => destination = canonical,
                    _ => continue,
                }
            }
            imported.insert((norm(Path::new(&source)), size, mtime), (digest, destination));
        }
        Ok(imported)
    }

    /// Checks the copy of each source in the library AND the source itself: before deleting a source, make
    /// sure it still has the imported content (a reformatted card can hold a new photo with the same name,
    /// size and date as an old one).
    fn verify_copies(&mut self, items: &[(PathBuf, Stat, (String, String))]) -> Result<HashSet<String>> {
        let library = self.library.clone();
        let checks = parallel(&self.control.clone(), &mut self.errors, items, self.workers.min(2), "verifying",
                              |item| file_name(&item.0), |(source, stat, (digest, destination))| {
            let copy = join_posix(&library, destination);
            if util::stat(&copy)?.size != stat.size || util::stat(source)? != *stat || sha256(&copy)? != *digest {
                return Ok(false);
            }
            // Same physical file (link): the verified copy is the source.
            let same = util::file_identity(source).is_some() && util::file_identity(source) == util::file_identity(&copy);
            Ok(same || sha256(source)? == *digest)
        })?;
        Ok(items.iter().zip(checks).filter(|(_, ok)| *ok == Some(true)).map(|(item, _)| norm(&item.0)).collect())
    }

    /// JSON written by Google Takeout (metadata of a photo or an album), recognised by its content: any other
    /// JSON (configuration, project...) is never deleted by the cleanup.
    fn google_json(path: &Path) -> bool {
        if util::suffix_lower(path) != ".json" || util::stat(path).map(|s| s.size > 1_000_000).unwrap_or(true) {
            return false;
        }
        let Ok(Value::Object(data)) = fs::read_to_string(path).map(|t| serde_json::from_str(&t).unwrap_or(Value::Null))
        else {
            return false;
        };
        data.contains_key("photoTakenTime") || data.contains_key("creationTime") || data.contains_key("albumData")
            || (data.contains_key("title") && (data.contains_key("date") || data.contains_key("access")))
    }

    /// Archive marked "imported" by an earlier import: each of its copies in the library must still exist with
    /// the imported content (they may have been deleted or changed since).
    fn imported_archive_ok(&mut self, archive: &Path) -> Result<bool> {
        let extraction: Option<String> = self
            .db
            .query_row("SELECT extraction FROM archives WHERE source=?", [util::path_string(archive)], |r| r.get(0))
            .optional()?
            .flatten();
        let Some(extraction) = extraction else { return Ok(false) };
        let prefix = format!("{}{}", util::path_string(&self.lib(&extraction)), std::path::MAIN_SEPARATOR);
        let rows: Vec<(String, String, String, Option<String>, Option<i64>)> = self
            .db
            .prepare("SELECT i.sha, i.destination, i.status, k.canonical, k.master FROM imports i
                      LEFT JOIN known k ON k.sha = i.sha
                      WHERE substr(i.source, 1, ?) = ? AND i.status IN ('copied','purged')")?
            .query_map(params![prefix.chars().count() as i64, prefix], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if rows.is_empty() {
            return Ok(false);
        }
        let library = self.library.clone();
        let copies: Vec<(String, String)> = rows
            .into_iter()
            .filter_map(|(sha, destination, status, canonical, master)| {
                if status == "purged" {
                    (master == Some(1)).then_some(canonical).flatten().map(|c| (sha, c))
                } else {
                    Some((sha, destination))
                }
            })
            .collect();
        let checks = parallel(&self.control.clone(), &mut self.errors, &copies, self.workers.min(2), "verifying",
                              |(_, path)| posix_name(path).to_string(),
                              |(sha, path)| Ok(sha256(&join_posix(&library, path))? == *sha))?;
        Ok(!copies.is_empty() && checks.iter().all(|ok| *ok == Some(true)))
    }

    /// An archive can only be deleted if it holds nothing but media files (and their Google JSON).
    fn only_media(&self, archive: &Path) -> bool {
        if matches!(media::archive_kind(archive), Some(media::ArchiveKind::TarGz | media::ArchiveKind::Tar)) {
            // Answer noted during extraction (rereading a .tgz of tens of GB would take too long).
            let digest: Option<String> = self
                .db
                .query_row("SELECT sha FROM archives WHERE source=?", [util::path_string(archive)], |r| r.get(0))
                .optional()
                .ok()
                .flatten()
                .flatten();
            return digest.and_then(|d| self.setting(&format!("archive_only_media:{d}"))).as_deref() == Some("1");
        }
        let Ok(file) = fs::File::open(archive) else { return false };
        let Ok(mut package) = zip::ZipArchive::new(file) else { return false };
        (0..package.len()).all(|number| {
            package.by_index_raw(number).is_ok_and(|entry| {
                let name = entry.name().to_string();
                let extension = suffix_lower(Path::new(&name));
                entry.is_dir() || media::is_media_ext(&extension) || extension == ".json"
                    || posix_name(name.trim_end_matches('/')).starts_with('.')
            })
        })
    }

    /// Fully imported archives: deletes their internal extraction (and the ZIP if asked).
    fn finish_archives(&mut self, source: &Path, delete_zips: bool, permanent: bool) -> Result<Report> {
        let imported = self.imported_map()?;
        let (mut done, mut deleted, mut freed) = (0u64, 0u64, 0u64);
        for archive in self.run_archives.clone() {
            let Some(members) = self.archive_members(&archive, &imported)? else { continue };
            if members.is_empty() || self.verify_copies(&members)?.len() != members.len() {
                continue; // incomplete: keep everything for resuming
            }
            let key = util::path_string(&archive);
            let extraction: Option<String> = self
                .db
                .query_row("SELECT extraction FROM archives WHERE source=?", [&key], |r| r.get(0))
                .optional()?
                .flatten();
            self.db.execute("UPDATE archives SET imported=1 WHERE source=?", [&key])?;
            if let Some(extraction) = extraction {
                let _ = fs::remove_dir_all(self.lib(&extraction));
            }
            done += 1;
            if delete_zips && inside(&archive, source) && self.only_media(&archive) {
                util::sync_filesystem(&self.library); // copies on disk before deleting the archive
                let size = util::stat(&archive).map(|s| s.size).unwrap_or(0);
                match discard(&archive, permanent) {
                    Ok(()) => {
                        deleted += 1;
                        freed += size;
                    }
                    Err(error) => self.error(&archive, format!("archive not deleted ({error})")),
                }
            }
        }
        Ok(json!({"archives_done": done, "archives_deleted": deleted, "archives_bytes": freed}))
    }

    fn clean_sources_inner(&mut self, source: &Path, permanent: bool) -> Result<Report> {
        let imported = self.imported_map()?;
        let mut media: Vec<(PathBuf, Stat, (String, String))> = Vec::new();
        let mut remaining: Vec<PathBuf> = Vec::new();
        for path in iter_media(source, &self.excluded, Extensions::Media) {
            let Ok(stat) = util::stat(&path) else { continue };
            match self.imported_copy(&path, &stat, &imported) {
                Some(row) => media.push((path, stat, row)),
                None => remaining.push(path),
            }
        }
        // Archives: deletable only if every one of their media files was imported.
        let mut archives = Vec::new();
        for archive in iter_media(source, &self.excluded, Extensions::Zip) {
            if let Some(members) = self.archive_members(&archive, &imported)? {
                media.extend(members.iter().cloned());
                archives.push((archive, members));
            }
        }
        let verified = self.verify_copies(&media)?;

        let mut users: HashMap<String, (PathBuf, HashSet<String>)> = HashMap::new(); // Google JSON → media files
        for path in media.iter().map(|m| &m.0).chain(remaining.iter()) {
            for sidecar in self.sidecars.find(path) {
                users.entry(norm(&sidecar)).or_insert_with(|| (sidecar.clone(), HashSet::new())).1.insert(norm(path));
            }
        }

        let mut deleted: HashSet<String> = HashSet::new();
        let mut deleted_bytes = 0u64;
        let mut touched: Vec<PathBuf> = Vec::new();
        let targets: Vec<(PathBuf, Stat)> = media
            .iter()
            .filter(|(p, _, _)| verified.contains(&norm(p)) && inside(p, source))
            .map(|(p, s, _)| (p.clone(), *s))
            .collect();
        // Recent copies must be on disk before anything is deleted.
        if !targets.is_empty() {
            util::sync_filesystem(&self.library);
        }
        for (index, (path, stat)) in targets.iter().enumerate() {
            self.emit("cleanup", index + 1, targets.len(), &format!("Deleting: {}", file_name(path)))?;
            if util::stat(path).ok() != Some(*stat) {
                self.error(path, "changed since verification: kept");
                continue;
            }
            if let Err(error) = discard(path, permanent) {
                self.error(path, format!("not deleted ({error})"));
                continue;
            }
            deleted.insert(norm(path));
            deleted_bytes += stat.size;
            touched.extend(path.parent().map(Path::to_path_buf));
        }
        for (sidecar, owners) in users.values() {
            if owners.is_subset(&deleted) && inside(sidecar, source) && sidecar.is_file() {
                match discard(sidecar, permanent) {
                    Ok(()) => touched.extend(sidecar.parent().map(Path::to_path_buf)),
                    Err(error) => self.error(sidecar, format!("not deleted ({error})")),
                }
            }
        }
        let mut deleted_archives = 0u64;
        for (archive, members) in &archives {
            if !members.iter().all(|(p, _, _)| verified.contains(&norm(p))) || !self.only_media(archive) {
                continue;
            }
            // Archive imported by an earlier import (extraction already deleted): its copies in the library are
            // checked again, they may have been deleted since.
            if members.is_empty() && !self.imported_archive_ok(archive)? {
                self.error(archive, "archive copies missing or changed in the library: kept");
                continue;
            }
            let size = util::stat(archive).map(|s| s.size).unwrap_or(0);
            if let Err(error) = discard(archive, permanent) {
                self.error(archive, format!("not deleted ({error})"));
                continue;
            }
            deleted_archives += 1;
            deleted_bytes += size;
            touched.extend(archive.parent().map(Path::to_path_buf));
            let key = util::path_string(archive);
            let extraction: Option<String> = self
                .db
                .query_row("SELECT extraction FROM archives WHERE source=?", [&key], |r| r.get(0))
                .optional()?
                .flatten();
            if let Some(extraction) = extraction {
                let _ = fs::remove_dir_all(self.lib(&extraction)); // internal copy
                self.db.execute("DELETE FROM archives WHERE source=?", [&key])?;
            }
        }
        // A folder emptied of its media where only JSON files remain (Google Takeout album metadata...): those
        // JSON files are now pointless, so they go too, otherwise the folder would never disappear.
        let mut folders: Vec<PathBuf> = touched.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
        folders.sort();
        for folder in folders {
            if norm(&folder) == norm(source) || !inside(&folder, source) {
                continue;
            }
            let Ok(entries) = fs::read_dir(&folder) else { continue };
            let entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            let only_json = !entries.is_empty() && entries.iter().all(|p| p.is_file() && Self::google_json(p));
            if only_json {
                for json in entries {
                    if let Err(error) = discard(&json, permanent) {
                        self.error(&json, format!("not deleted ({error})"));
                    }
                }
            }
        }
        // Removes only the folders emptied by the cleanup (never the source itself), except on a device.
        if !self.keep_folders {
            remove_empty_parents(touched, source);
        }
        Ok(json!({"deleted": deleted.len() as u64 + deleted_archives, "deleted_bytes": deleted_bytes,
                  "kept_sources": remaining.len()}))
    }

    /// Media files extracted from an archive, or None if the archive is not fully imported.
    #[allow(clippy::type_complexity)]
    fn archive_members(&self, archive: &Path, imported: &HashMap<(String, i64, i64), (String, String)>)
                       -> Result<Option<Vec<(PathBuf, Stat, (String, String))>>> {
        let Ok(stat) = util::stat(archive) else { return Ok(None) };
        let row: Option<(Option<i64>, Option<i64>, Option<String>, i64, i64)> = self
            .db
            .query_row("SELECT size,mtime_ns,extraction,incomplete,imported FROM archives WHERE source=?",
                       [util::path_string(archive)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .optional()?;
        let Some((size, mtime, extraction, incomplete, done)) = row else { return Ok(None) };
        if (size, mtime) != (Some(stat.size as i64), Some(stat.mtime_ns)) || incomplete != 0 {
            return Ok(None);
        }
        if done != 0 {
            return Ok(Some(Vec::new())); // already fully verified: deletable
        }
        let folder = self.lib(&extraction.unwrap_or_default());
        if matches!(media::archive_kind(archive), Some(media::ArchiveKind::TarGz | media::ArchiveKind::Tar)) {
            // Complete extraction (incomplete = 0): the extracted folder mirrors the archive's media exactly.
            let mut members = Vec::new();
            for target in iter_media(&folder, &[], Extensions::Media) {
                let Ok(target_stat) = util::stat(&target) else { return Ok(None) };
                let Some(copy) = self.imported_copy(&target, &target_stat, imported) else { return Ok(None) };
                members.push((target, target_stat, copy));
            }
            return Ok((!members.is_empty()).then_some(members));
        }
        let members = (|| -> Option<Vec<(PathBuf, Stat, (String, String))>> {
            let mut package = zip::ZipArchive::new(fs::File::open(archive).ok()?).ok()?;
            let mut members = Vec::new();
            for number in 0..package.len() {
                let entry = package.by_index_raw(number).ok()?;
                let name = entry.name().to_string();
                if entry.is_dir() || !media::is_media_ext(&suffix_lower(Path::new(&name))) {
                    continue;
                }
                let target = join_posix(&folder, &name.replace('\\', "/"));
                let target_stat = util::stat(&target).ok()?; // encrypted, skipped or not extracted file
                let copy = self.imported_copy(&target, &target_stat, imported)?;
                members.push((target, target_stat, copy));
            }
            (!members.is_empty()).then_some(members)
        })();
        Ok(members)
    }

    // ------------------------------------------------------------------ emptying duplicates

    /// Deletes the copies in duplicates whose original is really present in dedup.
    pub fn clear_duplicates(&mut self, permanent: bool) -> Result<Report> {
        let duplicates = self.library.join("duplicates");
        let _lock = self.lock()?;
        self.errors.clear();
        let files = sorted_casefold(iter_media(&duplicates, &[], Extensions::Media));
        let mut rows: HashMap<String, String> = HashMap::new();
        {
            let mut statement = self.db.prepare(
                "SELECT destination, sha FROM imports WHERE status='copied' AND destination LIKE 'duplicates/%'")?;
            for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (destination, digest) = row?;
                rows.insert(norm(&self.lib(&destination)), digest);
            }
        }
        let catalogue: HashMap<String, (String, i64)> = self
            .db
            .prepare("SELECT sha, canonical, master FROM known")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?;
        let library = self.library.clone();
        let originals = parallel(&self.control.clone(), &mut self.errors, &files, self.workers.min(2),
                                 "verifying", |p| file_name(p), |path| {
            let digest = match rows.get(&norm(path)) {
                Some(digest) => digest.clone(),
                None => sha256(path)?,
            };
            let Some((canonical, master)) = catalogue.get(&digest) else { return Ok(None) };
            let copy = join_posix(&library, canonical);
            if !(canonical.starts_with("dedup/") && copy.is_file()) {
                return Ok(None);
            }
            if *master == 1 && sha256(&copy)? != digest {
                return Ok(None); // inconsistent catalogue: touch nothing
            }
            Ok(Some(canonical.clone()))
        })?;
        let (mut deleted, mut kept, mut freed) = (0u64, 0u64, 0u64);
        let mut touched = Vec::new();
        for (index, (path, canonical)) in files.iter().zip(originals).enumerate() {
            self.emit("duplicates", index + 1, files.len(), &format!("Deleting: {}", file_name(path)))?;
            if canonical.flatten().is_none() {
                kept += 1;
                continue;
            }
            let size = util::stat(path).map(|s| s.size).unwrap_or(0);
            if let Err(error) = discard(path, permanent) {
                self.error(path, format!("not deleted ({error})"));
                kept += 1;
                continue;
            }
            for sidecar in util::sidecars_of(path) {
                let _ = discard(&sidecar, permanent);
            }
            let relative = self.rel(path);
            self.db.execute("UPDATE imports SET status='purged' WHERE destination=?", [&relative])?;
            deleted += 1;
            freed += size;
            touched.extend(path.parent().map(Path::to_path_buf));
        }
        remove_empty_parents(touched, &duplicates);
        let result = json!({"deleted": deleted, "deleted_bytes": freed, "kept": kept, "errors": self.errors});
        self.emit("done", 1, 1, &format!("Duplicates deleted: {deleted}, kept: {kept}."))?;
        Ok(result)
    }

    // ------------------------------------------------------------------ moves and review

    fn record_pair(&self, keep_sha: &str, keep_path: &str, other_sha: &str, other_path: &str, reason: &str,
                   status: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO pairs(keep_sha,keep_path,other_sha,other_path,reason,status,created) VALUES(?,?,?,?,?,?,?)
             ON CONFLICT(keep_sha, other_sha) DO UPDATE SET
                keep_path=excluded.keep_path, other_path=excluded.other_path,
                reason=excluded.reason, status=excluded.status",
            params![keep_sha, keep_path, other_sha, other_path, reason, status, now()],
        )?;
        Ok(())
    }

    fn rename_everywhere(&self, old: &str, new: &str) -> Result<()> {
        // All or nothing (savepoint, also usable inside an ongoing transaction): the catalogue is never left
        // half updated.
        self.db.execute_batch("SAVEPOINT rename_everywhere")?;
        let result = (|| -> Result<()> {
            for sql in ["UPDATE known SET canonical=? WHERE canonical=?",
                    "UPDATE imports SET destination=? WHERE destination=?",
                    "UPDATE pairs SET keep_path=? WHERE keep_path=?",
                    "UPDATE pairs SET other_path=? WHERE other_path=?"] {
                self.db.execute(sql, params![new, old])?;
            }
            self.after_relocate(old, new)
        })();
        if result.is_err() {
            let _ = self.db.execute_batch("ROLLBACK TO rename_everywhere");
        }
        self.db.execute_batch("RELEASE rename_everywhere")?;
        result
    }

    /// Moves a library file (and its JSON files), updating the whole catalogue.
    fn relocate(&self, relative: &str, kind: &str, bucket: &str, digest: &str) -> Result<String> {
        let old = self.lib(relative);
        let target = self.unique_destination(kind, bucket, &old, digest, None)?;
        util::replace(&old, &target)?;
        util::move_sidecars(&old, &target)?;
        let new = self.rel(&target);
        self.rename_everywhere(relative, &new)?;
        let (dedup, duplicates) = (self.library.join("dedup"), self.library.join("duplicates"));
        let mut folder = old.parent().map(Path::to_path_buf);
        while let Some(current) = folder {
            if norm(&current) == norm(&dedup) || norm(&current) == norm(&duplicates) || !inside(&current, &self.library)
                || fs::remove_dir(&current).is_err()
            {
                break;
            }
            folder = current.parent().map(Path::to_path_buf);
        }
        Ok(new)
    }

    /// Puts a library file back at an exact location (undo, rename).
    fn move_exact(&self, relative: &str, target: &str) -> Result<String> {
        let (old, new) = (self.lib(relative), self.lib(target));
        if new.exists() {
            return Err(anyhow!("{target} already exists"));
        }
        if let Some(parent) = new.parent() {
            fs::create_dir_all(parent)?;
        }
        util::replace(&old, &new)?;
        util::move_sidecars(&old, &new)?;
        self.rename_everywhere(relative, target)?;
        Ok(target.to_string())
    }

    /// Undoes the last applied deduplication: every file goes back to where it was before.
    pub fn undo_dedup(&mut self, batch: Option<&str>) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let batch = match batch {
            Some(batch) => batch.to_string(),
            None => match self
                .db
                .query_row("SELECT batch FROM pairs WHERE status='done' AND batch IS NOT NULL ORDER BY batch DESC LIMIT 1",
                           [], |r| r.get::<_, String>(0))
                .optional()?
            {
                Some(batch) => batch,
                None => return Ok(json!({"restored": 0, "batch": null, "errors": []})),
            },
        };
        type Row = (i64, String, String, String, Option<String>, Option<String>);
        let rows: Vec<Row> = self
            .db
            .prepare("SELECT id, keep_path, other_sha, other_path, from_keep, from_other FROM pairs
                      WHERE status='done' AND batch=? ORDER BY id DESC")?
            .query_map([&batch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut restored = 0;
        for (id, mut keep_path, other_sha, mut other_path, from_keep, from_other) in rows {
            let outcome = (|| -> Result<()> {
                if let Some(from) = from_keep.as_ref().filter(|f| **f != keep_path) {
                    keep_path = self.move_exact(&keep_path, from)?;
                }
                if let Some(from) = from_other.as_ref().filter(|f| **f != other_path) {
                    other_path = self.move_exact(&other_path, from)?;
                }
                if !other_sha.starts_with("copy:") {
                    self.db.execute("UPDATE known SET master=1, canonical=? WHERE sha=?", params![other_path, other_sha])?;
                }
                self.db.execute("UPDATE pairs SET keep_path=?, other_path=?, status='pending', batch=NULL WHERE id=?",
                                params![keep_path, other_path, id])?;
                Ok(())
            })();
            match outcome {
                Ok(()) => restored += 1,
                Err(error) => {
                    let path = PathBuf::from(&other_path);
                    self.error(&path, format!("not restored ({error:#})"));
                }
            }
        }
        Ok(json!({"restored": restored, "batch": batch, "errors": self.errors}))
    }

    /// Favourites, albums and the gallery index follow the moved file.
    fn after_relocate(&self, old: &str, new: &str) -> Result<()> {
        self.db.execute("UPDATE OR REPLACE media SET path=? WHERE path=?", params![new, old])?;
        self.db.execute("UPDATE OR IGNORE album_items SET path=? WHERE path=?", params![new, old])?;
        if !new.starts_with("dedup/") {
            self.db.execute("DELETE FROM media WHERE path=?", [new])?;
            self.db.execute("DELETE FROM album_items WHERE path=?", [new])?;
        }
        Ok(())
    }

    fn date_of(&self, digest: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT capture_date FROM known WHERE sha=?", [digest], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    fn make_master(&self, digest: &str, relative: &str) -> Result<()> {
        let date = self.date_of(digest)?;
        let changed = self.db.execute("UPDATE known SET master=1, canonical=? WHERE sha=?", params![relative, digest])?;
        if changed == 0 {
            let size = util::stat(&self.lib(relative))?.size;
            self.db.execute(
                "INSERT INTO known(sha,size,canonical,capture_date,date_source,master) VALUES(?,?,?,?,NULL,1)",
                params![digest, size as i64, relative, date],
            )?;
        }
        Ok(())
    }

    /// Looks for near-duplicates already in dedup ("to review" pairs, nothing is moved).
    pub fn scan_library(&mut self) -> Result<Report> {
        if !self.similar {
            return Err(anyhow!("Searching for near-duplicates needs normal or loose sensitivity."));
        }
        let _lock = self.lock()?;
        self.errors.clear();
        let found = self.scan_pairs()?;
        self.emit("done", 1, 1, &format!("Search done: {found} near-duplicate(s) to review."))?;
        Ok(json!({"found": found, "errors": self.errors}))
    }

    fn scan_pairs(&mut self) -> Result<u64> {
        self.prepare_index()?;
        let known_pairs: HashSet<(String, String)> = self
            .db
            .prepare("SELECT keep_sha, other_sha FROM pairs")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries: Vec<Entry> = self.index.as_ref().map(|i| i.entries.values().cloned().collect()).unwrap_or_default();
        entries.sort_by_cached_key(|e| (std::cmp::Reverse(e.info.pixels()), e.info.taken.is_none(), fold(&e.path)));
        let mut claimed: HashSet<String> = HashSet::new();
        let mut found = 0;
        let total = entries.len();
        for (index, mut entry) in entries.into_iter().enumerate() {
            self.emit("searching", index + 1, total, &format!("Comparing: {}", posix_name(&entry.path)))?;
            if claimed.contains(&entry.sha) {
                continue;
            }
            let path = self.lib(&entry.path);
            if !path.is_file() {
                continue;
            }
            let candidates = self.index.as_ref().map(|i| i.candidates(&entry.info)).unwrap_or_default();
            for mut other in candidates {
                if other.sha == entry.sha || claimed.contains(&other.sha) || self.excluded_pair(&entry.sha, &other.sha)
                    || known_pairs.contains(&(entry.sha.clone(), other.sha.clone()))
                    || known_pairs.contains(&(other.sha.clone(), entry.sha.clone()))
                {
                    continue;
                }
                let mut info = entry.info.clone();
                let reason = match self.compare(&path, &mut info, &mut other) {
                    Ok(reason) => reason,
                    Err(error) if util::fatal_in(&error) => return Err(error),
                    Err(_) => None,
                };
                entry.info.pixel = info.pixel.clone();
                let Some(reason) = reason else { continue };
                let entry_dropped = Self::better(&other.info, other.size, &entry);
                let (keep, drop) = if entry_dropped { (&other, &entry) } else { (&entry, &other) };
                self.record_pair(&keep.sha, &keep.path, &drop.sha, &drop.path, reason, "pending")?;
                claimed.insert(drop.sha.clone());
                found += 1;
                if entry_dropped {
                    break;
                }
            }
        }
        Ok(found)
    }

    fn dims(&self, sha: &str, path: &Path, exists: bool) -> (u32, u32) {
        let row: Option<(Option<u32>, Option<u32>)> = self
            .db
            .query_row("SELECT width, height FROM fingerprints WHERE sha=?", [sha], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .ok()
            .flatten();
        match row {
            Some((Some(w), Some(h))) if w > 0 => (w, h),
            _ if exists => {
                let info = media_info(path);
                (info.width, info.height)
            }
            _ => (0, 0),
        }
    }

    pub fn list_pairs(&self, statuses: &[&str]) -> Result<Vec<Pair>> {
        let marks = vec!["?"; statuses.len()].join(",");
        let rows: Vec<(i64, String, String, String, String, String, String, Option<String>)> = self
            .db
            .prepare(&format!(
                "SELECT id, keep_sha, keep_path, other_sha, other_path, reason, status, created
                 FROM pairs WHERE status IN ({marks}) ORDER BY status DESC, id"))?
            .query_map(rusqlite::params_from_iter(statuses.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut result = Vec::new();
        for (id, keep_sha, keep_path, other_sha, other_path, reason, status, created) in rows {
            let (keep, other) = (self.lib(&keep_path), self.lib(&other_path));
            let (keep_exists, other_exists) = (keep.is_file(), other.is_file());
            if !(keep_exists && other_exists) {
                self.db.execute("UPDATE pairs SET status='gone' WHERE id=?", [id])?;
                continue;
            }
            result.push(Pair {
                label: match_label(&reason).to_string(),
                keep_size: util::stat(&keep).map(|s| s.size).unwrap_or(0),
                other_size: util::stat(&other).map(|s| s.size).unwrap_or(0),
                keep_dims: self.dims(&keep_sha, &keep, keep_exists),
                other_dims: self.dims(&other_sha, &other, other_exists),
                id, keep_sha, keep_path, other_sha, other_path, reason, status, created, keep_exists, other_exists,
            });
        }
        Ok(result)
    }

    pub fn pending_pairs(&self) -> Result<Vec<Pair>> {
        self.list_pairs(&["pending", "auto"])
    }

    /// confirm: the other file goes to duplicates · swap: keep the other one · both: they are not duplicates.
    pub fn resolve_pair(&mut self, pair_id: i64, action: &str) -> Result<Report> {
        if !["confirm", "swap", "both"].contains(&action) {
            return Err(anyhow!("{action}"));
        }
        let _lock = self.lock()?;
        self.resolve(pair_id, action)
    }

    /// The kept version was "undated" but the other one had been filed: it takes its place.
    fn keep_manual_place(&self, keep_path: &str, keep_sha: &str, freed_folder: &str) -> Result<String> {
        if keep_path.starts_with("dedup/unknown-date/") && freed_folder.starts_with("dedup/")
            && !freed_folder.starts_with("dedup/unknown-date") && freed_folder != "dedup"
        {
            return self.relocate(keep_path, "dedup", &freed_folder["dedup/".len()..], keep_sha);
        }
        Ok(keep_path.to_string())
    }

    fn under_dedup(relative: &str) -> Result<String> {
        let parent = posix_parent(relative);
        if parent == "dedup" {
            return Ok(String::new());
        }
        parent
            .strip_prefix("dedup/")
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{relative} is not in dedup"))
    }

    fn resolve(&mut self, pair_id: i64, action: &str) -> Result<Report> {
        let row: Option<(String, String, String, String)> = self
            .db
            .query_row("SELECT keep_sha, keep_path, other_sha, other_path FROM pairs WHERE id=?", [pair_id],
                       |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        let Some((mut keep_sha, mut keep_path, mut other_sha, mut other_path)) = row else {
            return Err(anyhow!("Pair not found."));
        };
        let (mut from_keep, mut from_other) = (keep_path.clone(), other_path.clone());
        let other_in_dedup = other_path.starts_with("dedup/");
        let copy = other_sha.starts_with("copy:"); // two strictly identical files in dedup
        let new_status;
        if copy {
            match action {
                "confirm" => {
                    let freed = posix_parent(&other_path);
                    other_path = self.relocate(&other_path, "duplicates", &Self::under_dedup(&keep_path)?, &keep_sha)?;
                    keep_path = self.keep_manual_place(&keep_path, &keep_sha, &freed)?;
                    new_status = "done";
                }
                "swap" => {
                    self.db.execute("UPDATE known SET canonical=? WHERE canonical=?", params![other_path, keep_path])?;
                    keep_path = self.relocate(&keep_path, "duplicates", &Self::under_dedup(&other_path)?, &keep_sha)?;
                    std::mem::swap(&mut keep_path, &mut other_path);
                    new_status = "done";
                }
                _ => new_status = "kept_both",
            }
        } else if action == "confirm" {
            if other_in_dedup {
                let freed = posix_parent(&other_path);
                let date = self.date_of(&keep_sha)?;
                let bucket = self.bucket(date.as_deref(), None);
                other_path = self.relocate(&other_path, "duplicates", &bucket, &other_sha)?;
                self.db.execute("UPDATE known SET master=0, canonical=? WHERE sha=?", params![keep_path, other_sha])?;
                self.db.execute("UPDATE known SET canonical=? WHERE canonical=?", params![keep_path, other_path])?;
                keep_path = self.keep_manual_place(&keep_path, &keep_sha, &freed)?;
            }
            new_status = "done";
        } else if action == "swap" {
            if !other_in_dedup {
                let date = self.date_of(&other_sha)?.or(self.date_of(&keep_sha)?);
                let bucket = self.bucket(date.as_deref(), None);
                other_path = self.relocate(&other_path, "dedup", &bucket, &other_sha)?;
            }
            let date = self.date_of(&other_sha)?.or(self.date_of(&keep_sha)?);
            let freed = posix_parent(&keep_path);
            let bucket = self.bucket(date.as_deref(), None);
            keep_path = self.relocate(&keep_path, "duplicates", &bucket, &keep_sha)?;
            self.make_master(&other_sha, &other_path)?;
            self.db.execute("UPDATE known SET master=0, canonical=? WHERE sha=?", params![other_path, keep_sha])?;
            self.db.execute("UPDATE known SET canonical=? WHERE canonical=?", params![other_path, keep_path])?;
            other_path = self.keep_manual_place(&other_path, &other_sha, &freed)?;
            std::mem::swap(&mut keep_sha, &mut other_sha);
            std::mem::swap(&mut keep_path, &mut other_path);
            new_status = "done";
        } else {
            if !other_in_dedup {
                let date = self.date_of(&other_sha)?;
                let bucket = self.bucket(date.as_deref(), None);
                other_path = self.relocate(&other_path, "dedup", &bucket, &other_sha)?;
            }
            self.make_master(&other_sha, &other_path)?;
            let (a, b) = if keep_sha <= other_sha { (&keep_sha, &other_sha) } else { (&other_sha, &keep_sha) };
            self.db.execute("INSERT OR IGNORE INTO exclusions VALUES(?,?)", params![a, b])?;
            new_status = "kept_both";
        }
        if action == "swap" {
            std::mem::swap(&mut from_keep, &mut from_other);
        }
        let batch = self.batch.clone().unwrap_or_else(now);
        self.db.execute(
            "UPDATE pairs SET keep_sha=?, keep_path=?, other_sha=?, other_path=?, status=?,
                              from_keep=?, from_other=?, batch=? WHERE id=?",
            params![keep_sha, keep_path, other_sha, other_path, new_status, from_keep, from_other, batch, pair_id],
        )?;
        Ok(json!({"keep": keep_path, "other": other_path, "status": new_status}))
    }

    // ------------------------------------------------------------------ integrity

    /// Recomputes the digests: missing, corrupt, hand-moved or uncatalogued files.
    pub fn verify(&mut self, index_orphans: bool) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let mut result = self.sync(true, index_orphans)?;
        let paths = self.verifiable_paths()?;
        self.record_verified(&paths, &result)?;
        result.as_object_mut().map(|o| o.remove("identical"));
        result["errors"] = self.take_errors();
        let problems = result["missing"].as_array().map_or(0, Vec::len) + result["corrupted"].as_array().map_or(0, Vec::len);
        self.emit("done", 1, 1, &format!("Verification done: {problems} problem(s)."))?;
        Ok(result)
    }

    /// Rolling (automatic) verification: fully rereads only the least recently verified share of the library
    /// (1 file in `days`), and checks that everything else is present. Run every day, it rereads each file once
    /// every `days` days without ever keeping the disk busy for hours on end.
    pub fn verify_rolling(&mut self, days: usize) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let mut paths = self.verifiable_paths()?;
        let last: HashMap<String, String> = self
            .db
            .prepare("SELECT path, verified_at FROM verifications")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // Never verified first, then the least recently verified.
        paths.sort_by_cached_key(|p| last.get(p).cloned().unwrap_or_default());
        paths.truncate(paths.len().div_ceil(days.max(1)));
        let selected: HashSet<String> = paths.iter().map(|p| norm(&self.lib(p))).collect();
        let mut result = self.sync_selected(true, true, Some(&selected))?;
        self.record_verified(&paths, &result)?;
        result.as_object_mut().map(|o| o.remove("identical"));
        result["hashed"] = json!(paths.len());
        result["errors"] = self.take_errors();
        let problems = result["missing"].as_array().map_or(0, Vec::len) + result["corrupted"].as_array().map_or(0, Vec::len);
        self.emit("done", 1, 1, &format!(
            "Daily verification: {} file(s) reread, {problems} problem(s).", paths.len()))?;
        Ok(result)
    }

    /// Files tracked by the catalogue (copies in dedup and in duplicates), as relative paths.
    fn verifiable_paths(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT canonical FROM known WHERE master=1
                      UNION SELECT destination FROM imports WHERE status='copied' AND destination LIKE 'duplicates/%'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Records the verification date of files reread without problems.
    fn record_verified(&self, paths: &[String], result: &Report) -> Result<()> {
        let problems: HashSet<&str> = ["missing", "corrupted"]
            .iter()
            .flat_map(|key| result[*key].as_array().into_iter().flatten().filter_map(Value::as_str))
            .collect();
        let at = now();
        let transaction = self.db.unchecked_transaction()?;
        for path in paths.iter().filter(|p| !problems.contains(p.as_str())) {
            transaction.execute("INSERT OR REPLACE INTO verifications VALUES(?,?)", params![path, at])?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Brings the catalogue in line with the disk. Files moved by hand inside dedup are tracked, not moved.
    fn sync(&mut self, full_hash: bool, index_orphans: bool) -> Result<Report> {
        self.sync_selected(full_hash, index_orphans, None)
    }

    /// Like sync; with `selected`, only those files (norm key) are fully reread, the others are only checked to
    /// be present.
    fn sync_selected(&mut self, full_hash: bool, index_orphans: bool, selected: Option<&HashSet<String>>)
                     -> Result<Report> {
        let masters: Vec<(PathBuf, String)> = self
            .db
            .prepare("SELECT sha, canonical FROM known WHERE master=1")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(sha, path)| (self.lib(&path), sha))
            .collect();
        let copies: Vec<(PathBuf, String)> = self
            .db
            .prepare("SELECT sha, destination FROM imports WHERE status='copied' AND destination LIKE 'duplicates/%'")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(sha, path)| (self.lib(&path), sha))
            .collect();
        let expected: Vec<(PathBuf, String)> = masters.iter().cloned().chain(copies).collect();
        let check = |(path, digest): &(PathBuf, String)| -> Result<&'static str> {
            if !path.is_file() {
                return Ok("missing");
            }
            let hash = full_hash && selected.is_none_or(|s| s.contains(&norm(path)));
            Ok(if !hash || sha256(path)? == *digest { "ok" } else { "corrupted" })
        };
        let states: Vec<Option<&str>> = if full_hash {
            parallel(&self.control.clone(), &mut self.errors, &expected, self.workers.min(2), "verifying",
                     |item| file_name(&item.0), check)?
        } else {
            expected.iter().map(|item| check(item).ok()).collect()
        };
        let mut missing: BTreeMap<String, String> = BTreeMap::new();
        let mut corrupted = Vec::new();
        let mut missing_masters: HashMap<String, String> = HashMap::new();
        for (index, ((path, digest), state)) in expected.iter().zip(&states).enumerate() {
            let relative = self.rel(path);
            match state {
                Some("missing") => {
                    missing.insert(relative.clone(), digest.clone());
                    if index < masters.len() {
                        missing_masters.insert(digest.clone(), relative);
                    }
                }
                Some("corrupted") => corrupted.push(relative),
                _ => {}
            }
        }
        let catalogued: HashSet<String> = expected.iter().map(|(p, _)| norm(p)).collect();
        let orphans: Vec<PathBuf> = iter_media(&self.library.join("dedup"), &[], Extensions::Media)
            .into_iter()
            .filter(|p| !catalogued.contains(&norm(p)))
            .collect();
        let analysed = parallel(&self.control.clone(), &mut self.errors, &orphans, self.workers, "new files",
                                |p| file_name(p), |path| Ok((sha256(path)?, media_info(path))))?;
        let (mut indexed, mut moved) = (0u64, 0u64);
        let mut identical: Vec<(String, String, String)> = Vec::new();
        let mut others = Vec::new();
        let transaction = self.db.unchecked_transaction()?;
        for (path, result) in orphans.iter().zip(analysed) {
            let Some((digest, info)) = result else { continue };
            let rel = self.rel(path);
            if let Some(old) = missing_masters.remove(&digest) {
                // same content, new location: moved by hand
                self.rename_everywhere(&old, &rel)?;
                missing.remove(&old);
                moved += 1;
                continue;
            }
            let row: Option<(String, i64)> = self
                .db
                .query_row("SELECT canonical, master FROM known WHERE sha=?", [&digest], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            match row {
                Some((canonical, 1)) => identical.push((rel, canonical, digest)), // two identical files in dedup
                Some(_) => others.push(rel),
                None if index_orphans => {
                    let (date, source) = self.capture_date(path, &info);
                    self.db.execute(
                        "INSERT INTO known(sha,size,canonical,capture_date,date_source,master) VALUES(?,?,?,?,?,1)",
                        params![digest, util::stat(path)?.size as i64, rel, date, source],
                    )?;
                    self.save_fingerprint(&digest, &info)?;
                    indexed += 1;
                }
                None => {}
            }
        }
        transaction.commit()?;
        let duplicates: Vec<String> = identical.iter().map(|(rel, _, _)| rel.clone()).chain(others).collect();
        Ok(json!({"checked": expected.len(), "missing": missing.keys().collect::<Vec<_>>(), "corrupted": corrupted,
                  "indexed": indexed, "moved": moved, "duplicates_in_dedup": duplicates,
                  "identical": identical}))
    }

    /// Deduplicates an existing library without filing it again.
    ///
    /// apply=false: analysis only (the duplicates found become "to review" pairs).
    /// apply=true:  each duplicate goes to duplicates; the kept photo does not move, except to take the place
    ///              of a copy filed by hand when it was itself undated.
    pub fn dedup_library(&mut self, apply: bool) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let sync = self.sync(false, true)?;
        let identical: Vec<(String, String, String)> = serde_json::from_value(sync["identical"].clone())?;
        for (rel, canonical, digest) in identical {
            let (mut keep, mut drop) = (canonical.clone(), rel.clone());
            // Prefer keeping the copy filed in a dated folder.
            if canonical.starts_with("dedup/unknown-date/") && !rel.starts_with("dedup/unknown-date/") {
                keep = rel.clone();
                drop = canonical.clone();
                self.db.execute("UPDATE known SET canonical=? WHERE canonical=?", params![keep, canonical])?;
            }
            let token = format!("copy:{}", &hex::encode(sha1::Sha1::digest(drop.as_bytes()))[..16]);
            self.record_pair(&digest, &keep, &token, &drop, MATCH_IDENTICAL, "pending")?;
        }
        if self.similar {
            self.scan_pairs()?;
        }
        let pending: Vec<(i64, String, String, String)> = self
            .db
            .prepare("SELECT id, keep_path, other_path, reason FROM pairs WHERE status='pending' AND other_path LIKE 'dedup/%'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let sizes: u64 = pending.iter().filter_map(|(_, _, other, _)| util::stat(&self.lib(other)).ok()).map(|s| s.size).sum();
        let mut result = json!({
            "moved_detected": sync["moved"], "indexed": sync["indexed"], "missing": sync["missing"],
            "identical": pending.iter().filter(|p| p.3 == MATCH_IDENTICAL).count(),
            "similar": pending.iter().filter(|p| p.3 != MATCH_IDENTICAL).count(),
            "bytes": sizes, "applied": false,
            "pairs": pending.iter().take(1000)
                .map(|(_, keep, other, reason)| json!({"keep": keep, "other": other, "reason": match_label(reason)}))
                .collect::<Vec<_>>(),
        });
        if apply {
            let mut done = 0;
            self.batch = Some(now());
            for (index, (pair_id, _, other, _)) in pending.iter().enumerate() {
                self.emit("deduplicating", index + 1, pending.len(), &format!("Duplicate: {}", posix_name(other)))?;
                match self.resolve(*pair_id, "confirm") {
                    Ok(_) => done += 1,
                    Err(error) if util::is_cancelled(&error) => return Err(error),
                    Err(error) => self.error(Path::new(other), format!("{error:#}")),
                }
            }
            self.batch = None;
            result["applied"] = json!(true);
            result["applied_count"] = json!(done);
        }
        result["errors"] = self.take_errors();
        self.emit("done", 1, 1, &format!("Deduplication: {} identical, {} near-duplicate(s), {} to free.",
                                            result["identical"], result["similar"], size_text(sizes)))?;
        Ok(result)
    }

    // ------------------------------------------------------------------ filing

    pub fn set_layout(&self, layout: &str) -> Result<()> {
        if !LAYOUTS.iter().any(|(key, _)| *key == layout) {
            return Err(anyhow!("Unknown layout: {layout}"));
        }
        self.set_setting("layout", layout)
    }

    /// Files dedup and duplicates again according to the chosen layout.
    pub fn reorganize(&mut self) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let masters: Vec<(String, String, Option<String>, Option<String>)> = self
            .db
            .prepare("SELECT k.sha, k.canonical, k.capture_date, f.camera
                      FROM known k LEFT JOIN fingerprints f ON f.sha = k.sha WHERE k.master = 1")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let by_path: HashMap<String, (Option<String>, Option<String>)> =
            masters.iter().map(|(_, path, date, camera)| (path.clone(), (date.clone(), camera.clone()))).collect();
        let mut moves: Vec<(String, &str, Option<String>, Option<String>, String)> = masters
            .iter()
            .map(|(sha, path, date, camera)| (path.clone(), "dedup", date.clone(), camera.clone(), sha.clone()))
            .collect();
        let copies: Vec<(String, String, Option<String>)> = self
            .db
            .prepare("SELECT i.sha, i.destination, k.canonical FROM imports i LEFT JOIN known k ON k.sha = i.sha
                      WHERE i.status='copied' AND i.destination LIKE 'duplicates/%'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (sha, destination, canonical) in copies {
            let (date, camera) = canonical.and_then(|c| by_path.get(&c).cloned()).unwrap_or((None, None));
            moves.push((destination, "duplicates", date, camera, sha));
        }
        let mut moved = 0;
        for (index, (path, kind, date, camera, digest)) in moves.iter().enumerate() {
            self.emit("filing", index + 1, moves.len(), &format!("Filing: {}", posix_name(path)))?;
            let bucket = self.bucket(date.as_deref(), camera.as_deref());
            let target = if bucket.is_empty() { kind.to_string() } else { format!("{kind}/{bucket}") };
            if posix_parent(path) == target || !self.lib(path).is_file() {
                continue;
            }
            match self.relocate(path, kind, &bucket, digest) {
                Ok(_) => moved += 1,
                Err(error) => self.error(Path::new(path), format!("not moved ({error:#})")),
            }
        }
        self.emit("done", 1, 1, &format!("Filing done: {moved} file(s) moved."))?;
        Ok(json!({"moved": moved, "errors": self.errors}))
    }

    // ------------------------------------------------------------------ dates

    /// Corrects the date of a media file in dedup; files it in the right folder and can write the EXIF (JPEG).
    pub fn set_date(&mut self, relative: &str, value: &str, write_exif: bool) -> Result<String> {
        let value = value.trim();
        let stamp = datetime_value(&if value.len() > 10 { value.to_string() } else { format!("{value} 12:00:00") })
            .or_else(|| datetime_value(&format!("{value}:00")))
            .ok_or_else(|| anyhow!("Invalid date: use YYYY-MM-DD or YYYY-MM-DD HH:MM."))?;
        let date = stamp[..10].to_string();
        let _lock = self.lock()?;
        let digest: Option<String> = self
            .db
            .query_row("SELECT sha FROM known WHERE canonical=? AND master=1", [relative], |r| r.get(0))
            .optional()?;
        let Some(mut digest) = digest else {
            return Err(anyhow!("This file is not catalogued: run \"Check library integrity\" in Tools first."));
        };
        let path = self.lib(relative);
        if write_exif && media::is_jpeg_ext(&path) {
            let edit = ExifEdit { datetime: Some(stamp.replace('-', ":")), clear_subsec: true, ..ExifEdit::default() };
            digest = self.rewrite_exif(&path, &digest, &edit, Some(&date), Some(&stamp))?;
        }
        self.db.execute(
            "UPDATE known SET capture_date=?, date_source='Manual correction' WHERE sha=? OR canonical=?",
            params![date, digest, relative],
        )?;
        let camera: Option<String> = self
            .db
            .query_row("SELECT camera FROM fingerprints WHERE sha=?", [&digest], |r| r.get(0))
            .optional()?
            .flatten();
        let bucket = self.bucket(Some(&date), camera.as_deref());
        let mut relative = relative.to_string();
        if posix_parent(&relative) != format!("dedup/{bucket}") {
            relative = self.relocate(&relative, "dedup", &bucket, &digest)?;
        }
        self.db.execute("UPDATE media SET date=?, taken=? WHERE path=?", params![date, stamp, relative])?;
        Ok(relative)
    }

    /// Edits the EXIF of a JPEG without recompressing the image; the old digest stays as an alias.
    fn rewrite_exif(&self, path: &Path, digest: &str, edit: &ExifEdit, date: Option<&str>, taken: Option<&str>)
                    -> Result<String> {
        let mut bytes = fs::read(path)?;
        exifedit::edit_jpeg(&mut bytes, edit)?;
        let temporary = util::with_added_suffix(path, ".partial-copy");
        let written = (|| -> Result<()> {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            util::copy_stat(path, &temporary);
            util::replace(&temporary, path)?;
            Ok(())
        })();
        if let Err(error) = written {
            util::remove_file_quiet(&temporary);
            return Err(error);
        }
        let new_digest = sha256(path)?;
        let relative = self.rel(path);
        // The old digest stays as an alias: the original source is still recognised.
        let row: Option<(Option<String>, Option<String>)> = self
            .db
            .query_row("SELECT capture_date, date_source FROM known WHERE sha=?", [digest], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        self.db.execute("UPDATE known SET master=0 WHERE sha=?", [digest])?;
        let (old_date, old_source) = row.unwrap_or((None, None));
        self.db.execute(
            "INSERT OR REPLACE INTO known(sha,size,canonical,capture_date,date_source,master) VALUES(?,?,?,?,?,1)",
            params![new_digest, util::stat(path)?.size as i64, relative, date.map(str::to_string).or(old_date),
                    if date.is_some() { Some("Manual correction".to_string()) } else { old_source }],
        )?;
        let mut info = media::image_info(path);
        if let Some(taken) = taken {
            info.taken = Some(taken.to_string());
        }
        self.save_fingerprint(&new_digest, &info)?;
        self.db.execute("UPDATE pairs SET keep_sha=? WHERE keep_sha=?", params![new_digest, digest])?;
        self.db.execute("UPDATE pairs SET other_sha=? WHERE other_sha=?", params![new_digest, digest])?;
        Ok(new_digest)
    }

    // ------------------------------------------------------------------ backup

    /// Incremental, verified copy of dedup (and duplicates) to target; nothing there is ever deleted.
    pub fn backup(&mut self, target: &Path, include_duplicates: bool) -> Result<Report> {
        let target = util::resolve(target);
        if norm(&target) == norm(&self.library) || inside(&target, &self.library) || inside(&self.library, &target) {
            return Err(anyhow!("Choose a backup folder outside the library."));
        }
        fs::create_dir_all(&target)?;
        let _lock = self.lock()?;
        self.errors.clear();
        let mut hashes: HashMap<String, String> = HashMap::new();
        // The catalogue of reference copies comes last: after an EXIF edit it has the up-to-date digest, while
        // the import row keeps the old one.
        for sql in ["SELECT sha, destination FROM imports WHERE status='copied'",
                    "SELECT sha, canonical FROM known WHERE master=1"] {
            let mut statement = self.db.prepare(sql)?;
            for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (sha, path) = row?;
                hashes.insert(path, sha);
            }
        }
        let folders: Vec<&str> = if include_duplicates { vec!["dedup", "duplicates"] } else { vec!["dedup"] };
        let mut todo: Vec<(PathBuf, String, u64)> = Vec::new();
        let mut skipped = 0u64;
        let mut present: HashSet<String> = HashSet::new();
        for folder in &folders {
            for path in iter_media(&self.library.join(folder), &[], Extensions::MediaAndJson) {
                let relative = self.rel(&path);
                present.insert(relative.clone());
                let destination = join_posix(&target, &relative);
                let Ok(metadata) = fs::metadata(&path) else { continue };
                if let Ok(other) = fs::metadata(&destination) {
                    let delta = (util::mtime_ns(&other) - util::mtime_ns(&metadata)).abs();
                    if other.len() == metadata.len() && delta < 2_000_000_000 {
                        skipped += 1;
                        continue;
                    }
                }
                todo.push((path, relative, metadata.len()));
            }
        }
        let (mut copied, mut copied_bytes) = (0u64, 0u64);
        for (index, (path, relative, size)) in todo.iter().enumerate() {
            self.emit("backup", index + 1, todo.len(), &format!("Backing up: {}", file_name(path)))?;
            let mut destination = join_posix(&target, relative);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            if destination.exists() {
                // A different file is already there: do not overwrite it, keep both.
                destination = util::with_name(&destination, &format!(
                    "{}__{}{}", util::stem(&destination), chrono::Local::now().format("%Y%m%d-%H%M%S"),
                    util::suffix(&destination)));
            }
            let expected = match hashes.get(relative) {
                Some(digest) => digest.clone(),
                None => sha256(path)?,
            };
            // Stale catalogue digest (edited file): recompute and retry once.
            let outcome = match Self::copy_verified(path, &destination, &expected) {
                Err(error) if error.downcast_ref::<SourceError>().is_some() => match sha256(path) {
                    Ok(fresh) if fresh != expected => Self::copy_verified(path, &destination, &fresh),
                    _ => Err(error),
                },
                other => other,
            };
            match outcome {
                Ok(()) => {
                    copied += 1;
                    copied_bytes += size;
                }
                Err(error) if error.downcast_ref::<SourceError>().is_some() => self.error(path, error),
                Err(error) => return Err(error),
            }
        }
        let catalogue = target.join("catalogue-cleanroom.sqlite");
        // Copy to a temporary file, then replace: an interrupted backup does not damage the previous one.
        let saved = (|| -> Result<()> {
            let temporary = util::with_added_suffix(&catalogue, ".tmp");
            util::remove_file_quiet(&temporary);
            {
                let mut copy = Connection::open(&temporary)?;
                let backup = rusqlite::backup::Backup::new(&self.db, &mut copy)?;
                backup.run_to_completion(i32::MAX, Duration::ZERO, None)?;
            }
            util::replace(&temporary, &catalogue)?;
            Ok(())
        })();
        if let Err(error) = saved {
            self.error(&catalogue, format!("catalogue not backed up ({error})"));
        }
        let extra = folders
            .iter()
            .flat_map(|folder| iter_media(&target.join(folder), &[], Extensions::Media))
            .filter(|path| !present.contains(&relative_posix(path, &target).unwrap_or_default()))
            .count();
        self.set_setting("last_backup", &json!({"target": util::path_string(&target), "date": now()}).to_string())?;
        self.emit("done", 1, 1, &format!("Backup done: {copied} file(s) copied."))?;
        Ok(json!({"copied": copied, "skipped": skipped, "bytes": copied_bytes, "extra": extra, "errors": self.errors}))
    }

    // ------------------------------------------------------------------ storage

    /// Replaces the identical duplicates in duplicates with hard links to the original.
    pub fn compact_duplicates(&mut self) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let rows: Vec<(String, String, String)> = self
            .db
            .prepare("SELECT i.destination, i.sha, k.canonical FROM imports i JOIN known k ON k.sha = i.sha
                      WHERE i.status='copied' AND i.destination LIKE 'duplicates/%' AND k.master=1")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut candidates: Vec<(PathBuf, PathBuf, String, u64)> = Vec::new();
        for (destination, digest, canonical) in rows {
            let (double, original) = (self.lib(&destination), self.lib(&canonical));
            let (Some(a), Some(b)) = (util::file_identity(&double), util::file_identity(&original)) else { continue };
            let (Ok(sa), Ok(sb)) = (util::stat(&double), util::stat(&original)) else { continue };
            if a != b && a.0 == b.0 && sa.size == sb.size {
                candidates.push((double, original, digest, sa.size));
            }
        }
        let checks = parallel(&self.control.clone(), &mut self.errors, &candidates, self.workers.min(2),
                              "verifying", |item| file_name(&item.0),
                              |(double, original, digest, _)| Ok(sha256(double)? == *digest && sha256(original)? == *digest))?;
        let (mut linked, mut saved) = (0u64, 0u64);
        for ((double, original, _, size), ok) in candidates.iter().zip(checks) {
            if ok != Some(true) {
                continue;
            }
            let temporary = util::with_added_suffix(double, ".tmp");
            util::remove_file_quiet(&temporary);
            match fs::hard_link(original, &temporary).and_then(|_| util::replace(&temporary, double)) {
                Ok(()) => {
                    linked += 1;
                    saved += size;
                }
                Err(error) => {
                    util::remove_file_quiet(&temporary);
                    self.error(double, format!("cannot link ({error})"));
                }
            }
        }
        self.emit("done", 1, 1, &format!("Compacting: {} freed.", size_text(saved)))?;
        Ok(json!({"linked": linked, "saved_bytes": saved, "errors": self.errors}))
    }

    /// Library usage: folders, years, types, largest files, reclaimable space.
    pub fn storage_stats(&self, top: usize) -> Result<Report> {
        let mut folders = serde_json::Map::new();
        let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
        let mut biggest: Vec<(u64, String)> = Vec::new();
        let mut seen: HashSet<(u64, u64)> = HashSet::new();
        let mut linked_duplicates = 0u64;
        for folder in ["dedup", "duplicates"] {
            let (mut total, mut count, mut real) = (0u64, 0u64, 0u64);
            for path in iter_media(&self.library.join(folder), &[], Extensions::Media) {
                let Ok(stat) = util::stat(&path) else { continue };
                total += stat.size;
                count += 1;
                match util::file_identity(&path) {
                    Some(identity) if !seen.insert(identity) => linked_duplicates += 1, // hard link: takes no space
                    _ => real += stat.size,
                }
                if folder == "dedup" {
                    let kind = if media::is_video(&path) { "video" } else if media::is_raw(&path) { "raw" } else { "photo" };
                    *kinds.entry(kind).or_default() += stat.size;
                    biggest.push((stat.size, self.rel(&path)));
                }
            }
            folders.insert(folder.into(), json!({"bytes": total, "real_bytes": real, "count": count}));
        }
        let mut years: BTreeMap<String, i64> = BTreeMap::new();
        {
            let mut statement =
                self.db.prepare("SELECT substr(capture_date,1,4), SUM(size) FROM known WHERE master=1 GROUP BY 1")?;
            for row in statement.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)))? {
                let (year, size) = row?;
                *years.entry(year.unwrap_or_else(|| "unknown".into())).or_default() += size.unwrap_or(0);
            }
        }
        biggest.sort_by(|a, b| b.cmp(a));
        biggest.truncate(top);
        let thumbnails = util::tree_size(&self.control_dir.join("thumbnails"));
        let extractions = util::tree_size(&self.control_dir.join("extracted-archives"));
        let catalogue = self.catalogue_size();
        let usage = util::disk_usage(&self.library);
        let mut years_json = serde_json::Map::new();
        for (year, size) in years.into_iter().rev() {
            years_json.insert(year, json!(size));
        }
        let duplicates_real = folders["duplicates"]["real_bytes"].clone();
        Ok(json!({
            "folders": folders, "years": years_json, "kinds": kinds, "linked_duplicates": linked_duplicates,
            "biggest": biggest.into_iter().map(|(size, path)| json!({"path": path, "bytes": size})).collect::<Vec<_>>(),
            "cache": {"thumbnails": thumbnails, "extracted-archives": extractions, "catalogue": catalogue},
            "disk": {"total": usage.total, "free": usage.free},
            "reclaimable": {"duplicates": duplicates_real, "extractions": extractions, "thumbnails": thumbnails},
        }))
    }

    fn catalogue_size(&self) -> u64 {
        fs::read_dir(&self.control_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("catalogue.sqlite"))
                    .filter_map(|e| e.metadata().ok())
                    .filter(|m| m.is_file())
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0)
    }

    /// Orphan thumbnails, finished extractions, temporary files, empty folders, compacted catalogue.
    pub fn clean_cache(&mut self) -> Result<Report> {
        let _lock = self.lock()?;
        let mut freed = 0u64;
        let mut removed: BTreeMap<&str, u64> = BTreeMap::new();
        let valid: HashSet<String> = iter_media(&self.library.join("dedup"), &[], Extensions::Media)
            .iter()
            .filter_map(|path| media::thumbnail_key(path).ok().map(|key| format!("{key}.jpg")))
            .collect();
        let thumbs = self.control_dir.join("thumbnails");
        if let Ok(entries) = fs::read_dir(&thumbs) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && !valid.contains(&file_name(&path)) {
                    freed += util::stat(&path).map(|s| s.size).unwrap_or(0);
                    if fs::remove_file(&path).is_ok() {
                        *removed.entry("thumbnails").or_default() += 1;
                    }
                }
            }
        }
        let used: HashSet<String> = self
            .db
            .prepare("SELECT extraction FROM archives WHERE imported=0")?
            .query_map([], |r| r.get::<_, Option<String>>(0))?
            .filter_map(|r| r.ok().flatten())
            .collect();
        if let Ok(entries) = fs::read_dir(self.control_dir.join("extracted-archives")) {
            for entry in entries.flatten() {
                let folder = entry.path();
                if folder.is_dir() && !used.contains(&self.rel(&folder)) {
                    freed += util::tree_size(&folder);
                    let _ = fs::remove_dir_all(&folder);
                    *removed.entry("extractions").or_default() += 1;
                }
            }
        }
        for base in [self.library.join("dedup"), self.library.join("duplicates"), self.control_dir.clone()] {
            for path in util::walk_files(&base) {
                let name = file_name(&path);
                if PARTIAL_SUFFIXES.iter().chain(migrate::LEGACY_PARTIAL_SUFFIXES).any(|s| name.ends_with(s)) {
                    freed += util::stat(&path).map(|s| s.size).unwrap_or(0);
                    if fs::remove_file(&path).is_ok() {
                        *removed.entry("temporary").or_default() += 1;
                    }
                }
            }
        }
        static NUMBERED: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\.\d+$").unwrap());
        for base in [self.library.join("dedup"), self.library.join("duplicates")] {
            for sidecar in util::walk_files(&base) {
                let name = file_name(&sidecar);
                if !name.ends_with(".json") {
                    continue;
                }
                let stem = match name.find(".supplemental-metadata") {
                    Some(index) => name[..index].to_string(),
                    None => name[..name.len() - 5].to_string(),
                };
                let owners = [stem.clone(), NUMBERED.replace(&stem, "").into_owned()];
                if !owners.iter().any(|owner| util::with_name(&sidecar, owner).exists()) {
                    freed += util::stat(&sidecar).map(|s| s.size).unwrap_or(0);
                    if fs::remove_file(&sidecar).is_ok() {
                        *removed.entry("orphan JSON").or_default() += 1;
                    }
                }
            }
        }
        for base in [self.library.join("dedup"), self.library.join("duplicates")] {
            let mut folders = util::walk_dirs(&base);
            folders.sort_by_key(|f| std::cmp::Reverse(f.components().count()));
            for folder in folders {
                if fs::remove_dir(&folder).is_ok() {
                    *removed.entry("empty folders").or_default() += 1;
                }
            }
        }
        let before = self.catalogue_size();
        // VACUUM rewrites the whole catalogue: only if it really frees space (more than 10%).
        let pages: i64 = self.db.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
        let free: i64 = self.db.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;")?;
        if pages > 0 && free * 10 > pages {
            self.db.execute_batch("VACUUM;")?;
        }
        let after = self.catalogue_size();
        freed += before.saturating_sub(after);
        Ok(json!({"freed_bytes": freed, "removed": removed}))
    }

    // ------------------------------------------------------------------ deleting photos

    /// Deletes photos from the library (to the trash); their contents will no longer be imported again.
    pub fn delete_media(&mut self, relatives: &[String], permanent: bool) -> Result<Report> {
        let _lock = self.lock()?;
        self.errors.clear();
        let (mut deleted, mut freed) = (0u64, 0u64);
        for relative in relatives {
            let path = self.lib(relative);
            let shas: Vec<String> = self
                .db
                .prepare("SELECT sha FROM known WHERE canonical=?")?
                .query_map([relative], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut duplicates: Vec<String> = Vec::new();
            for sha in &shas {
                let mut statement =
                    self.db.prepare("SELECT destination FROM imports WHERE sha=? AND destination LIKE 'duplicates/%'")?;
                for row in statement.query_map([sha], |r| r.get::<_, String>(0))? {
                    duplicates.push(row?);
                }
            }
            let size = util::stat(&path).map(|s| s.size);
            let outcome = size.map_err(anyhow::Error::from).and_then(|size| discard(&path, permanent).map(|_| size));
            let size = match outcome {
                Ok(size) => size,
                Err(error) => {
                    self.error(&path, format!("not deleted ({error})"));
                    continue;
                }
            };
            for sidecar in util::sidecars_of(&path) {
                let _ = discard(&sidecar, permanent);
            }
            for duplicate in &duplicates {
                // copies of the same photo in duplicates
                let copy = self.lib(duplicate);
                if copy.is_file() {
                    let _ = discard(&copy, permanent);
                }
            }
            let name = file_name(&path);
            for digest in &shas {
                self.db.execute("INSERT OR REPLACE INTO rejected VALUES(?,?,?)", params![digest, name, now()])?;
                self.db.execute("UPDATE imports SET status='purged', reason='rejected' WHERE sha=?", [digest])?;
                self.db.execute("DELETE FROM known WHERE sha=?", [digest])?;
                self.db.execute("DELETE FROM fingerprints WHERE sha=?", [digest])?;
            }
            self.db.execute("UPDATE pairs SET status='gone' WHERE keep_path=? OR other_path=?", params![relative, relative])?;
            self.db.execute("DELETE FROM media WHERE path=?", [relative])?;
            self.db.execute("DELETE FROM album_items WHERE path=?", [relative])?;
            deleted += 1;
            freed += size;
        }
        Ok(json!({"deleted": deleted, "deleted_bytes": freed, "errors": self.errors}))
    }

    pub fn rejected_list(&self) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        Ok(self
            .db
            .prepare("SELECT sha, name, added FROM rejected ORDER BY added DESC")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Allows deleted photos to be imported again.
    pub fn forget_rejected(&self) -> Result<i64> {
        let count = self.db.query_row("SELECT COUNT(*) FROM rejected", [], |r| r.get(0))?;
        self.db.execute("DELETE FROM rejected", [])?;
        self.db.execute("DELETE FROM imports WHERE reason='rejected'", [])?;
        Ok(count)
    }

    pub fn import_history(&self, limit: usize) -> Result<Vec<ImportRun>> {
        Ok(self
            .db
            .prepare("SELECT started, finished, source, unique_count, duplicates, rejected, bytes, saved_bytes, errors
                      FROM import_runs ORDER BY id DESC LIMIT ?")?
            .query_map([limit as i64], |r| {
                Ok(ImportRun {
                    started: r.get(0)?,
                    finished: r.get(1)?,
                    source: r.get(2)?,
                    unique: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    duplicates: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    rejected: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    bytes: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                    saved_bytes: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    errors: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------------------------ automatic dating

    /// Suggests a date for the photos in unknown-date, without changing anything.
    ///
    /// Sources, from most to least reliable: name or folder of the original file, photos imported from the
    /// same original folder, file modification date.
    pub fn suggest_dates(&self) -> Result<Vec<DateSuggestion>> {
        let mut sources: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut statement =
                self.db.prepare("SELECT source, destination FROM imports WHERE status IN ('copied','purged')")?;
            for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (source, destination) = row?;
                sources.entry(destination).or_default().push(source);
            }
        }
        let mut folder_dates: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut statement = self.db.prepare(
                "SELECT i.source, k.capture_date FROM imports i JOIN known k ON k.sha = i.sha
                 WHERE k.capture_date IS NOT NULL AND length(k.capture_date) >= 10")?;
            for row in statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                let (source, date) = row?;
                let parent = Path::new(&source).parent().map(util::path_string).unwrap_or_default();
                folder_dates.entry(parent).or_default().push(date[..10].to_string());
            }
        }
        let mut files = iter_media(&self.library.join("dedup").join("unknown-date"), &[], Extensions::Media);
        files.sort_by_cached_key(|p| fold(&file_name(p)));
        let mut suggestions = Vec::new();
        for path in files {
            let relative = self.rel(&path);
            let origins = sources.get(&relative).cloned().unwrap_or_default();
            let mut found: Option<(String, String)> = None;
            for source in &origins {
                let source = Path::new(source);
                if let Some(date) = filename_date(&file_name(source)).or_else(|| folder_month(source)) {
                    found = Some((date, "original name or folder".into()));
                    break;
                }
            }
            if found.is_none() {
                for source in &origins {
                    let parent = Path::new(source).parent().map(util::path_string).unwrap_or_default();
                    let mut neighbours = folder_dates.get(&parent).cloned().unwrap_or_default();
                    if !neighbours.is_empty() {
                        neighbours.sort();
                        let count = neighbours.len();
                        found = Some((neighbours[count / 2].clone(), format!("{count} photo(s) from the same folder")));
                        break;
                    }
                }
            }
            if found.is_none() {
                if let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) {
                    let stamp: chrono::DateTime<chrono::Local> = modified.into();
                    use chrono::Datelike;
                    if (1990..=chrono::Local::now().year()).contains(&stamp.year()) {
                        found = Some((stamp.format("%Y-%m-%d").to_string(), "file modification date".into()));
                    }
                }
            }
            if let Some((date, origin)) = found {
                let date = if date.len() >= 10 { date } else { format!("{date}-01") };
                suggestions.push(DateSuggestion { path: relative, date, origin });
            }
        }
        Ok(suggestions)
    }

    pub fn apply_dates(&mut self, suggestions: &[DateSuggestion]) -> Report {
        let mut dated = 0;
        let mut errors = Vec::new();
        for item in suggestions {
            match self.set_date(&item.path, &item.date, false) {
                Ok(_) => dated += 1,
                Err(error) => errors.push(format!("{}: {error:#}", item.path)),
            }
        }
        json!({"dated": dated, "errors": errors})
    }

    // ------------------------------------------------------------------ rotation and renaming

    /// Rotates a JPEG by a quarter turn by changing only the EXIF orientation (lossless).
    pub fn rotate(&mut self, relative: &str, clockwise: bool) -> Result<String> {
        let path = self.lib(relative);
        if !media::is_jpeg_ext(&path) {
            return Err(anyhow!("Lossless rotation is only possible for JPEG files."));
        }
        let _lock = self.lock()?;
        let digest: Option<String> = self
            .db
            .query_row("SELECT sha FROM known WHERE canonical=? AND master=1", [relative], |r| r.get(0))
            .optional()?;
        let current = super::imaging::read_exif(&path).and_then(|e| e.orientation).unwrap_or(1) as u16;
        let next = ROTATE_CW
            .iter()
            .find_map(|(from, to)| if clockwise { (*from == current).then_some(*to) } else { (*to == current).then_some(*from) })
            .unwrap_or(if clockwise { 6 } else { 8 });
        let edit = ExifEdit { orientation: Some(next), ..ExifEdit::default() };
        match digest {
            Some(digest) => {
                self.rewrite_exif(&path, &digest, &edit, None, None)?;
            }
            None => {
                // Uncatalogued file: atomic rewrite (temporary file, then replace), never in place.
                if !relative.starts_with("dedup/") {
                    return Err(anyhow!("Only photos in dedup can be rotated."));
                }
                let mut bytes = fs::read(&path)?;
                exifedit::edit_jpeg(&mut bytes, &edit)?;
                let temporary = util::with_added_suffix(&path, ".partial-copy");
                let written = (|| -> Result<()> {
                    let mut file = fs::File::create(&temporary)?;
                    file.write_all(&bytes)?;
                    file.sync_all()?;
                    util::copy_stat(&path, &temporary);
                    util::replace(&temporary, &path)?;
                    Ok(())
                })();
                if let Err(error) = written {
                    util::remove_file_quiet(&temporary);
                    return Err(error);
                }
            }
        }
        self.db.execute("UPDATE media SET width=height, height=width WHERE path=?", [relative])?;
        Ok(relative.to_string())
    }

    /// Renames media files after their capture date (2024-07-14_18-30-05.jpg).
    pub fn rename_by_date(&mut self, relatives: &[String]) -> Result<Report> {
        let mut renamed = serde_json::Map::new();
        let mut skipped = Vec::new();
        let _lock = self.lock()?;
        for relative in relatives {
            let path = self.lib(relative);
            let mut info = media_info(&path);
            if info.taken.is_none() {
                let date: Option<String> = self
                    .db
                    .query_row("SELECT capture_date FROM known WHERE canonical=?", [relative], |r| r.get(0))
                    .optional()?
                    .flatten();
                if let Some(date) = date.filter(|d| d.len() >= 10) {
                    info.date = Some(date);
                }
            }
            let Some(stem) = date_stem(&info) else {
                skipped.push(relative.clone());
                continue;
            };
            let extension = suffix_lower(&path);
            let mut target = util::with_name(&path, &format!("{stem}{extension}"));
            let mut number = 1;
            while target.exists() && target != path {
                target = util::with_name(&path, &format!("{stem}_{number}{extension}"));
                number += 1;
            }
            if target == path {
                continue;
            }
            let new = self.rel(&target);
            renamed.insert(relative.clone(), json!(self.move_exact(relative, &new)?));
        }
        Ok(json!({"renamed": renamed, "skipped": skipped}))
    }
}

/// Adds the keys of one JSON object to another.
pub fn merge(target: &mut Value, extra: Value) {
    if let (Some(target), Value::Object(extra)) = (target.as_object_mut(), extra) {
        for (key, value) in extra {
            target.insert(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets() {
        assert_eq!(layout_bucket("month", Some("2024-07-14"), None), "2024/07");
        assert_eq!(layout_bucket("day", Some("2024-07-14"), None), "2024/07/14");
        assert_eq!(layout_bucket("year", Some("2024-07"), None), "2024");
        assert_eq!(layout_bucket("camera", Some("2024-07-14"), Some("google pixel 7")), "google pixel 7/2024/07");
        assert_eq!(layout_bucket("camera", None, None), "unknown-camera/unknown-date");
        assert_eq!(layout_bucket("month", None, None), "unknown-date");
    }

    #[test]
    fn db_hashes_roundtrip() {
        let value = Some(u64::MAX - 5);
        assert_eq!(from_db(to_db(value)), value);
    }
}
